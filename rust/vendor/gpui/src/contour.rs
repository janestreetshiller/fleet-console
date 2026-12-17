//! Validated contour geometry and bounded antialiased clip custody.
//! Geometry comes from the caller's actual shape owner; this module never
//! replaces an outline with a circular rounded rectangle.

use crate::{Bounds, Hsla, Path, PathBuilder, Pixels, Point, ScaledPixels, point, size};
use anyhow::{Context as _, Result, ensure};
use parking_lot::Mutex;
use resvg::tiny_skia;
use std::{collections::VecDeque, sync::Arc};

/// Maximum vertices in one validated contour.
pub const MAX_CONTOUR_POINTS: usize = 256;
/// Maximum nested nonrectangular clip scopes.
pub const MAX_CONTOUR_DEPTH: usize = 8;
pub(crate) const MAX_MASKS: usize = 512;
pub(crate) const MASK_HEADER_WORDS: usize = 4;
pub(crate) const MASK_RECORD_WORDS: usize = 8;
const MASK_TABLE_WORDS: usize = MASK_HEADER_WORDS + MAX_MASKS * MASK_RECORD_WORDS;
const MAX_MASK_PIXELS: usize = 4 * 1024 * 1024;
const MAX_MASK_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 128;
const MAX_SHADOW_SAMPLES: usize = 64 * 1024 * 1024;
#[path = "contour_worker.rs"]
mod worker;
pub(crate) use worker::MaskWorker;
#[path = "contour_hit.rs"]
mod hit;
#[path = "contour_analytic.rs"]
pub(crate) mod analytic;
pub use analytic::AnalyticOutline;
pub use hit::{
    ContourGeometryOutline, ContourGeometrySegment, ContourGeometrySnapshot, ContourHitRegion,
};

/// A shadow of the inverse outline, clipped inside the original outline.
/// Radius uses the existing GPUI shadow convention (Gaussian sigma = radius/2).
/// Source parameters are retained; equivalence to a native compositor requires
/// runtime pixel comparison.
#[derive(Clone, Copy, Debug)]
pub struct ContourInnerShadow {
    /// Shadow tint, including source opacity.
    pub color: Hsla,
    /// Logical blur radius. Device radii above 64 pixels are refused.
    pub blur_radius: Pixels,
    /// Logical displacement of the inverse-outline shadow.
    pub offset: Point<Pixels>,
}

/// One source vertical-gradient stop. Multi-stop stroke rendering splits the
/// actual mesh at these positions while retaining each full gradient band.
#[derive(Clone, Copy, Debug)]
pub struct ContourGradientStop {
    /// Position within the original measured frame, between zero and one.
    pub position: f32,
    /// Source color including opacity.
    pub color: Hsla,
}

/// A line or cubic from a source-owned closed outline. Cubic coefficients are
/// retained for both GPU tessellation and antialiased coverage rasterization.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContourSegment {
    /// Continue the outline with a straight segment.
    LineTo(Point<Pixels>),
    /// Continue with a cubic Bézier, in control/control/end order.
    CubicTo(Point<Pixels>, Point<Pixels>, Point<Pixels>),
}

/// An immutable, simple polygon in actual window-local logical coordinates.
/// Source owners can supply sampled continuous/eroded curves without guessing
/// a reduced radius. Fill and clipping use the same validated point sequence.
#[derive(Clone, Debug)]
pub struct PaintContour {
    points: Arc<[Point<Pixels>]>,
    bounds: Bounds<Pixels>,
    fill: Arc<Path<Pixels>>,
    segments: Option<Arc<[ContourSegment]>>,
    holes: Arc<[PaintContour]>,
    analytic: Option<AnalyticOutline>,
}
impl PaintContour {
    /// Attach the analytic outline this geometry describes. Clips, fills and
    /// shadows of fully analytic chains are evaluated per pixel on the GPU and
    /// never wait for coverage preparation; the retained geometry still owns
    /// hit testing and native export.
    pub fn with_analytic(mut self, outline: AnalyticOutline) -> Result<Self> {
        ensure!(outline.valid(), "invalid analytic contour outline");
        self.analytic = Some(outline);
        Ok(self)
    }
    /// The analytic outline, when the owner supplied one.
    pub fn analytic(&self) -> Option<&AnalyticOutline> {
        self.analytic.as_ref()
    }
    /// Whether this outline and all of its holes are analytic.
    pub fn is_analytic(&self) -> bool {
        self.analytic.is_some() && self.holes.iter().all(|hole| hole.analytic.is_some())
    }
    /// Validate and tessellate one finite, simple source-owned polygon.
    pub fn from_polygon(mut points: Vec<Point<Pixels>>) -> Result<Self> {
        ensure!(
            points.len() <= MAX_CONTOUR_POINTS + 1,
            "contour point budget exceeded"
        );
        ensure!(
            points
                .iter()
                .all(|p| p.x.0.is_finite() && p.y.0.is_finite()),
            "nonfinite contour point"
        );
        points.dedup();
        if points.len() > 1 && points.first() == points.last() {
            points.pop();
        }
        ensure!(
            (3..=MAX_CONTOUR_POINTS).contains(&points.len()),
            "contour requires three bounded distinct points"
        );
        let mut minimum = points[0];
        let mut maximum = points[0];
        let mut area = 0_f64;
        for (index, p) in points.iter().enumerate() {
            minimum.x = minimum.x.min(p.x);
            minimum.y = minimum.y.min(p.y);
            maximum.x = maximum.x.max(p.x);
            maximum.y = maximum.y.max(p.y);
            let q = points[(index + 1) % points.len()];
            area += f64::from(p.x.0) * f64::from(q.y.0) - f64::from(q.x.0) * f64::from(p.y.0);
            for other in index + 2..points.len() {
                if index == 0 && other == points.len() - 1 {
                    continue;
                }
                ensure!(
                    !segments_cross(*p, q, points[other], points[(other + 1) % points.len()]),
                    "contour self-intersects"
                );
            }
        }
        let bounds = Bounds::new(minimum, size(maximum.x - minimum.x, maximum.y - minimum.y));
        ensure!(
            area.is_finite()
                && area.abs() > f64::EPSILON
                && bounds.size.width.0.is_finite()
                && bounds.size.height.0.is_finite()
                && bounds.size.width.0 > 0.
                && bounds.size.height.0 > 0.,
            "degenerate contour"
        );
        let mut builder = PathBuilder::fill();
        builder.move_to(points[0]);
        for p in &points[1..] {
            builder.line_to(*p);
        }
        builder.close();
        Ok(Self {
            points: points.into(),
            bounds,
            fill: Arc::new(builder.build()?),
            segments: None,
            holes: Arc::from([]),
            analytic: None,
        })
    }
    /// Cut out bounded source-owned rings with the same even-odd rule as the
    /// native backer FillStyle. Nested compounds are refused; no cover-colored
    /// rectangle or overlaid sheet substitutes for the actual hole.
    pub fn with_holes(outer: &Self, holes: Vec<Self>) -> Result<Self> {
        ensure!(
            outer.holes.is_empty()
                && holes.len() <= 4
                && holes.iter().all(|hole| hole.holes.is_empty()),
            "contour hole/depth budget exceeded"
        );
        for hole in &holes {
            ensure!(
                outer.bounds.intersect(&hole.bounds) == hole.bounds,
                "contour hole extends beyond outer bounds"
            );
        }
        let mut contour = outer.clone();
        let mut builder = PathBuilder::fill().with_style(crate::PathStyle::Fill(
            crate::FillOptions::default().with_fill_rule(crate::FillRule::EvenOdd),
        ));
        outer.append_to(&mut builder);
        for hole in &holes {
            hole.append_to(&mut builder);
        }
        contour.fill = Arc::new(builder.build()?);
        contour.holes = holes.into();
        Ok(contour)
    }
    /// Retain the caller's finite cubic coefficients instead of replacing the
    /// curve with rounded-rectangle radii. The bounded 16-step topology check
    /// matches the source corner sampler; callers must own a simple outline.
    pub fn from_closed_segments(
        start: Point<Pixels>,
        segments: Vec<ContourSegment>,
    ) -> Result<Self> {
        ensure!(
            !segments.is_empty() && segments.len() <= 64,
            "contour segment budget exceeded"
        );
        let mut samples = vec![start];
        let mut current = start;
        let mut minimum = start;
        let mut maximum = start;
        for segment in &segments {
            let controls: &[Point<Pixels>] = match segment {
                ContourSegment::LineTo(to) => std::slice::from_ref(to),
                ContourSegment::CubicTo(a, b, to) => &[*a, *b, *to],
            };
            for control in controls {
                ensure!(
                    control.x.0.is_finite() && control.y.0.is_finite(),
                    "nonfinite contour control"
                );
                minimum.x = minimum.x.min(control.x);
                minimum.y = minimum.y.min(control.y);
                maximum.x = maximum.x.max(control.x);
                maximum.y = maximum.y.max(control.y);
            }
            match *segment {
                ContourSegment::LineTo(to) => {
                    samples.push(to);
                    current = to;
                }
                ContourSegment::CubicTo(a, b, to) => {
                    for step in 1..=16 {
                        let t = step as f32 / 16.;
                        let u = 1. - t;
                        samples.push(point(
                            Pixels(
                                u * u * u * current.x.0
                                    + 3. * u * u * t * a.x.0
                                    + 3. * u * t * t * b.x.0
                                    + t * t * t * to.x.0,
                            ),
                            Pixels(
                                u * u * u * current.y.0
                                    + 3. * u * u * t * a.y.0
                                    + 3. * u * t * t * b.y.0
                                    + t * t * t * to.y.0,
                            ),
                        ));
                    }
                    current = to;
                }
            }
            ensure!(
                samples.len() <= MAX_CONTOUR_POINTS + 1,
                "contour sample budget exceeded"
            );
        }
        // Native Float coefficients multiplied in CGFloat can straddle an
        // axis midpoint by less than one GPUI coordinate ULP. Collapse only
        // those adjacent samples for topology validation; the original cubic
        // coefficients remain untouched in both actual fill and raster paths.
        let close = |a: &Point<Pixels>, b: &Point<Pixels>| {
            (a.x.0 - b.x.0).abs() <= 4. * f32::EPSILON * a.x.0.abs().max(b.x.0.abs()).max(1.)
                && (a.y.0 - b.y.0).abs() <= 4. * f32::EPSILON * a.y.0.abs().max(b.y.0.abs()).max(1.)
        };
        samples.dedup_by(|a, b| close(a, b));
        if samples.len() > 1
            && close(
                &samples[0],
                samples.last().expect("nonempty bounded samples"),
            )
        {
            samples.pop();
        }
        let mut contour = Self::from_polygon(samples)?;
        contour.bounds = Bounds::new(minimum, size(maximum.x - minimum.x, maximum.y - minimum.y));
        ensure!(
            contour.bounds.size.width.0.is_finite() && contour.bounds.size.height.0.is_finite(),
            "contour control bounds overflow"
        );
        let mut builder = PathBuilder::fill();
        append_segments(&mut builder, start, &segments);
        contour.fill = Arc::new(builder.build()?);
        contour.segments = Some(segments.into());
        Ok(contour)
    }
    /// Validated polygon points, or topology samples when original cubics exist.
    /// Native adapters must use `segments` when present to preserve coefficients.
    pub fn points(&self) -> &[Point<Pixels>] {
        &self.points
    }
    /// Original line/cubic coefficients, beginning at `points()[0]`, when the
    /// source owner supplied segments. Immutable adapters must preserve these
    /// exact coefficients rather than substitute the topology samples.
    pub fn segments(&self) -> Option<&[ContourSegment]> {
        self.segments.as_deref()
    }
    /// Validated even-odd holes belonging to the same immutable outline.
    /// Native child adapters can export the exact compound without guessing
    /// a covering background or replacing a hole with a rectangular inset.
    pub fn holes(&self) -> &[PaintContour] {
        &self.holes
    }
    /// A containing rectangle of the outline and any cubic controls.
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }
    /// Inspect this exact supplied geometry at a known scale/clip. UI semantic
    /// capture must use Window's actual current prepaint chain instead of
    /// estimating a contour from node bounds. This also supports native adapter
    /// integration and isolated geometry fixtures without a window.
    pub fn hit_region(&self, scale: f32, clip: Bounds<Pixels>) -> Result<ContourHitRegion> {
        let scope = ContourScope::default();
        let _guard = scope.push(self, scale, clip.scale(scale))?;
        Ok(ContourHitRegion {
            chain: scope.custody().context("missing contour hit custody")?,
            scale,
            worker: None,
            local_cache: Arc::default(),
        })
    }
    /// Retained geometry data bytes, excluding allocator metadata. Caches can
    /// charge this conservative value even when immutable data is shared.
    pub fn retained_data_bytes(&self) -> usize {
        std::mem::size_of_val(self.points.as_ref())
            + self
                .segments
                .as_ref()
                .map_or(0, |segments| std::mem::size_of_val(segments.as_ref()))
            + self.fill.vertices.capacity() * std::mem::size_of::<crate::PathVertex<Pixels>>()
            + self
                .holes
                .iter()
                .map(Self::retained_data_bytes)
                .sum::<usize>()
    }
    pub(crate) fn fill_path(&self) -> Path<Pixels> {
        self.fill.as_ref().clone()
    }
    pub(crate) fn stroke_path(&self, width: Pixels) -> Result<Path<Pixels>> {
        ensure!(
            width.0.is_finite() && width.0 > 0.,
            "invalid contour stroke width"
        );
        let mut builder = PathBuilder::stroke(width);
        self.append_to(&mut builder);
        for hole in self.holes.iter() {
            hole.append_to(&mut builder);
        }
        builder.build()
    }
    pub(crate) fn stroke_gradient_paths(
        &self,
        width: Pixels,
        reference: Bounds<Pixels>,
        clip: Bounds<Pixels>,
        stops: &[ContourGradientStop],
    ) -> Result<Vec<(Path<Pixels>, crate::Background)>> {
        ensure!(
            (2..=8).contains(&stops.len()),
            "contour gradient stop budget exceeded"
        );
        ensure!(
            stops.first().is_some_and(|stop| stop.position == 0.)
                && stops.last().is_some_and(|stop| stop.position == 1.),
            "contour gradient must span its actual reference frame"
        );
        ensure!(
            [
                reference.origin.x.0,
                reference.origin.y.0,
                reference.size.width.0,
                reference.size.height.0,
                clip.origin.x.0,
                clip.origin.y.0,
                clip.size.width.0,
                clip.size.height.0
            ]
            .iter()
            .all(|value| value.is_finite())
                && reference.size.width.0 > 0.
                && reference.size.height.0 > 0.,
            "invalid contour gradient frame"
        );
        ensure!(
            stops.iter().all(|stop| stop.position.is_finite()
                && (0.0..=1.0).contains(&stop.position)
                && [stop.color.h, stop.color.s, stop.color.l, stop.color.a]
                    .iter()
                    .all(|value| value.is_finite() && (0.0..=1.0).contains(value)))
                && stops
                    .windows(2)
                    .all(|pair| pair[0].position <= pair[1].position),
            "invalid contour gradient stops"
        );
        let path = self.stroke_path(width)?;
        let mut output = Vec::with_capacity(stops.len() - 1);
        let mut vertices = 0_usize;
        for pair in stops.windows(2) {
            if pair[0].position == pair[1].position {
                continue;
            }
            let top = reference.origin.y.0 + reference.size.height.0 * pair[0].position;
            let bottom = reference.origin.y.0 + reference.size.height.0 * pair[1].position;
            let band = Bounds::new(
                point(reference.left(), Pixels(top)),
                size(reference.size.width, Pixels(bottom - top)),
            );
            let visible = band.intersect(&clip);
            if visible.is_empty() {
                continue;
            }
            let mut split = path.clone();
            split.vertices.clear();
            split.bounds = band;
            for triangle in path.vertices.chunks_exact(3) {
                let polygon = clip_triangle(triangle, visible);
                for index in 1..polygon.len().saturating_sub(1) {
                    let (a, b, c) = (&polygon[0], &polygon[index], &polygon[index + 1]);
                    let area = (b.xy_position.x.0 - a.xy_position.x.0)
                        * (c.xy_position.y.0 - a.xy_position.y.0)
                        - (b.xy_position.y.0 - a.xy_position.y.0)
                            * (c.xy_position.x.0 - a.xy_position.x.0);
                    if area == 0. {
                        continue;
                    }
                    vertices += 3;
                    ensure!(vertices <= 65536, "contour gradient vertex budget exceeded");
                    split.vertices.extend([a.clone(), b.clone(), c.clone()]);
                }
            }
            if !split.vertices.is_empty() {
                output.push((
                    split,
                    crate::linear_gradient(
                        180.,
                        crate::linear_color_stop(pair[0].color, 0.),
                        crate::linear_color_stop(pair[1].color, 1.),
                    ),
                ));
            }
        }
        Ok(output)
    }
    fn append_to(&self, builder: &mut PathBuilder) {
        if let Some(segments) = &self.segments {
            append_segments(builder, self.points[0], segments);
        } else {
            builder.move_to(self.points[0]);
            for p in &self.points[1..] {
                builder.line_to(*p);
            }
            builder.close();
        }
    }
    fn scaled(&self, scale: f32) -> Result<ScaledContour> {
        ensure!(scale.is_finite() && scale > 0., "invalid contour scale");
        let bounds = self.bounds.scale(scale);
        ensure!(
            [
                bounds.origin.x.0,
                bounds.origin.y.0,
                bounds.size.width.0,
                bounds.size.height.0,
                bounds.right().0,
                bounds.bottom().0,
            ]
            .iter()
            .all(|value| value.is_finite()),
            "scaled contour bounds overflow"
        );
        let points = self
            .points
            .iter()
            .map(|p| p.scale(scale))
            .collect::<Vec<_>>();
        ensure!(
            points
                .iter()
                .all(|p| p.x.0.is_finite() && p.y.0.is_finite()),
            "scaled contour overflow"
        );
        Ok(ScaledContour {
            points: points.into(),
            bounds,
            segments: self.segments.as_ref().map(|segments| {
                segments
                    .iter()
                    .map(|segment| match segment {
                        ContourSegment::LineTo(to) => ScaledSegment::LineTo(to.scale(scale)),
                        ContourSegment::CubicTo(a, b, to) => {
                            ScaledSegment::CubicTo(a.scale(scale), b.scale(scale), to.scale(scale))
                        }
                    })
                    .collect::<Vec<_>>()
                    .into()
            }),
            holes: self
                .holes
                .iter()
                .map(|hole| hole.scaled(scale))
                .collect::<Result<Vec<_>>>()?
                .into(),
            analytic: self.analytic.map(|outline| outline.scaled(scale)),
        })
    }
}
fn clip_triangle(
    triangle: &[crate::PathVertex<Pixels>],
    bounds: Bounds<Pixels>,
) -> Vec<crate::PathVertex<Pixels>> {
    let mut polygon = triangle.to_vec();
    for (axis, edge, leading) in [
        (0, bounds.left().0, true),
        (0, bounds.right().0, false),
        (1, bounds.top().0, true),
        (1, bounds.bottom().0, false),
    ] {
        if polygon.is_empty() {
            break;
        }
        let coordinate = |p: &crate::PathVertex<Pixels>| {
            if axis == 0 {
                p.xy_position.x.0
            } else {
                p.xy_position.y.0
            }
        };
        let inside = |p: &crate::PathVertex<Pixels>| {
            if leading {
                coordinate(p) >= edge
            } else {
                coordinate(p) <= edge
            }
        };
        let mut clipped = Vec::with_capacity(7);
        let mut previous = polygon.last().expect("nonempty clipped polygon");
        for current in &polygon {
            if inside(previous) != inside(current) {
                let t =
                    (edge - coordinate(previous)) / (coordinate(current) - coordinate(previous));
                let mut vertex = previous.clone();
                vertex.xy_position = point(
                    Pixels(
                        previous.xy_position.x.0
                            + (current.xy_position.x.0 - previous.xy_position.x.0) * t,
                    ),
                    Pixels(
                        previous.xy_position.y.0
                            + (current.xy_position.y.0 - previous.xy_position.y.0) * t,
                    ),
                );
                if axis == 0 {
                    vertex.xy_position.x = Pixels(edge);
                } else {
                    vertex.xy_position.y = Pixels(edge);
                }
                vertex.st_position = point(
                    previous.st_position.x + (current.st_position.x - previous.st_position.x) * t,
                    previous.st_position.y + (current.st_position.y - previous.st_position.y) * t,
                );
                clipped.push(vertex);
            }
            if inside(current) {
                clipped.push(current.clone());
            }
            previous = current;
        }
        polygon = clipped;
    }
    polygon
}
fn append_segments(builder: &mut PathBuilder, start: Point<Pixels>, segments: &[ContourSegment]) {
    builder.move_to(start);
    for segment in segments {
        match *segment {
            ContourSegment::LineTo(to) => builder.line_to(to),
            ContourSegment::CubicTo(a, b, to) => builder.cubic_bezier_to(to, a, b),
        }
    }
    builder.close();
}
fn segments_cross(a: Point<Pixels>, b: Point<Pixels>, c: Point<Pixels>, d: Point<Pixels>) -> bool {
    fn orient(a: Point<Pixels>, b: Point<Pixels>, c: Point<Pixels>) -> f64 {
        (f64::from(b.x.0) - f64::from(a.x.0)) * (f64::from(c.y.0) - f64::from(a.y.0))
            - (f64::from(b.y.0) - f64::from(a.y.0)) * (f64::from(c.x.0) - f64::from(a.x.0))
    }
    fn contains(a: Point<Pixels>, b: Point<Pixels>, c: Point<Pixels>) -> bool {
        c.x >= a.x.min(b.x) && c.x <= a.x.max(b.x) && c.y >= a.y.min(b.y) && c.y <= a.y.max(b.y)
    }
    let p = orient(a, b, c);
    let q = orient(a, b, d);
    let r = orient(c, d, a);
    let s = orient(c, d, b);
    ((p < 0. && q > 0. || p > 0. && q < 0.) && (r < 0. && s > 0. || r > 0. && s < 0.))
        || (p == 0. && contains(a, b, c))
        || (q == 0. && contains(a, b, d))
        || (r == 0. && contains(c, d, a))
        || (s == 0. && contains(c, d, b))
}

#[derive(Clone, Debug, PartialEq)]
struct ScaledContour {
    points: Arc<[Point<ScaledPixels>]>,
    bounds: Bounds<ScaledPixels>,
    segments: Option<Arc<[ScaledSegment]>>,
    holes: Arc<[ScaledContour]>,
    analytic: Option<analytic::ScaledAnalytic>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum ScaledSegment {
    LineTo(Point<ScaledPixels>),
    CubicTo(
        Point<ScaledPixels>,
        Point<ScaledPixels>,
        Point<ScaledPixels>,
    ),
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClipChain {
    contours: Arc<[ScaledContour]>,
    clip: Bounds<ScaledPixels>,
    effect: Option<InnerShadowMask>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct InnerShadowMask {
    blur_radius: f32,
    offset: Point<ScaledPixels>,
}
impl ClipChain {
    /// GPU terms for a chain whose every contour and hole is analytic.
    fn analytic_terms(&self) -> Option<Vec<[u32; analytic::TERM_WORDS]>> {
        let mut terms = Vec::new();
        let last = self.contours.len().checked_sub(1)?;
        for (index, contour) in self.contours.iter().enumerate() {
            let target = if index == last && self.effect.is_some() {
                analytic::FLAG_SHADOW_TARGET
            } else {
                0
            };
            terms.push(contour.analytic?.term(target));
            for hole in contour.holes.iter() {
                terms.push(hole.analytic?.term(analytic::FLAG_HOLE | target));
            }
        }
        if let Some(effect) = self.effect {
            terms.push([
                (effect.blur_radius / 2.).to_bits(),
                effect.offset.x.0.to_bits(),
                effect.offset.y.0.to_bits(),
                0,
                0,
                0,
                analytic::FLAG_EFFECT,
                0,
            ]);
        }
        Some(terms)
    }
    pub(crate) fn analytic_coverage(&self, p: Point<ScaledPixels>) -> Option<f32> {
        let terms = self.analytic_terms()?;
        Some(if self.clip.contains(&p) {
            analytic::coverage(&terms, [p.x.0, p.y.0])
        } else {
            0.
        })
    }
    fn retained_geometry_bytes(&self) -> usize {
        fn charge(contour: &ScaledContour) -> usize {
            std::mem::size_of_val(contour.points.as_ref())
                + contour
                    .segments
                    .as_ref()
                    .map_or(0, |segments| std::mem::size_of_val(segments.as_ref()))
                + contour.holes.iter().map(charge).sum::<usize>()
        }
        self.contours.iter().map(charge).sum()
    }
    fn bounds(&self) -> Bounds<ScaledPixels> {
        self.contours.iter().fold(self.clip, |bounds, contour| {
            bounds.intersect(&contour.bounds)
        })
    }
}
pub(crate) type ContourCustody = Option<Arc<ClipChain>>;

#[derive(Default)]
pub(crate) struct ContourScope(Arc<Mutex<ContourCustody>>);
pub(crate) struct ContourScopeGuard {
    state: Arc<Mutex<ContourCustody>>,
    previous: ContourCustody,
}
impl Drop for ContourScopeGuard {
    fn drop(&mut self) {
        *self.state.lock() = self.previous.take();
    }
}
impl ContourScope {
    pub(crate) fn restore(&self, custody: ContourCustody) -> ContourScopeGuard {
        let mut state = self.0.lock();
        let previous = std::mem::replace(&mut *state, custody);
        ContourScopeGuard {
            state: self.0.clone(),
            previous,
        }
    }
    pub(crate) fn push(
        &self,
        contour: &PaintContour,
        scale: f32,
        clip: Bounds<ScaledPixels>,
    ) -> Result<ContourScopeGuard> {
        ensure!(
            clip.origin.x.0.is_finite()
                && clip.origin.y.0.is_finite()
                && clip.size.width.0.is_finite()
                && clip.size.height.0.is_finite(),
            "nonfinite contour clip bounds"
        );
        let scaled = contour.scaled(scale)?;
        let mut state = self.0.lock();
        let previous = state.clone();
        let mut contours = previous
            .as_ref()
            .map_or_else(Vec::new, |chain| chain.contours.to_vec());
        ensure!(
            contours.len() < MAX_CONTOUR_DEPTH,
            "contour depth budget exceeded"
        );
        contours.push(scaled);
        let clip = previous
            .as_ref()
            .map_or(clip, |chain| clip.intersect(&chain.clip));
        *state = Some(Arc::new(ClipChain {
            contours: contours.into(),
            clip,
            effect: None,
        }));
        Ok(ContourScopeGuard {
            state: self.0.clone(),
            previous,
        })
    }
    pub(crate) fn push_inner_shadow(
        &self,
        contour: &PaintContour,
        shadow: &ContourInnerShadow,
        scale: f32,
        clip: Bounds<ScaledPixels>,
    ) -> Result<ContourScopeGuard> {
        ensure!(
            [
                shadow.color.h,
                shadow.color.s,
                shadow.color.l,
                shadow.color.a
            ]
            .iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(value)),
            "invalid contour shadow color"
        );
        let blur_radius = shadow.blur_radius.0 * scale;
        let offset = shadow.offset.scale(scale);
        ensure!(
            blur_radius.is_finite()
                && (0.0..=64.0).contains(&blur_radius)
                && offset.x.0.is_finite()
                && offset.y.0.is_finite()
                && offset.x.0.abs() <= 4096.
                && offset.y.0.abs() <= 4096.,
            "contour shadow parameter budget exceeded"
        );
        let guard = self.push(contour, scale, clip)?;
        let mut state = self.0.lock();
        let current = state.as_ref().context("missing contour shadow custody")?;
        let mut chain = current.as_ref().clone();
        chain.effect = Some(InnerShadowMask {
            blur_radius,
            offset,
        });
        *state = Some(Arc::new(chain));
        Ok(guard)
    }
    /// Scope the band between an analytic outline and the same outline eroded
    /// by `width`, for a stroke whose centerline sits `width / 2` inside it.
    pub(crate) fn push_analytic_band(
        &self,
        outline: &AnalyticOutline,
        width: Pixels,
        scale: f32,
        clip: Bounds<ScaledPixels>,
    ) -> Result<ContourScopeGuard> {
        ensure!(
            outline.valid() && width.0.is_finite() && width.0 > 0.,
            "invalid analytic contour band"
        );
        let mut outer = *outline;
        outer.level -= width / 2.;
        let mut inner = *outline;
        inner.level += width / 2.;
        let bounds = outline.reference.scale(scale);
        let rectangle = |analytic: AnalyticOutline, holes: Vec<ScaledContour>| ScaledContour {
            points: Arc::from([
                bounds.origin,
                point(bounds.right(), bounds.top()),
                point(bounds.right(), bounds.bottom()),
                point(bounds.left(), bounds.bottom()),
            ]),
            bounds,
            segments: None,
            holes: holes.into(),
            analytic: Some(analytic.scaled(scale)),
        };
        let band = rectangle(outer, vec![rectangle(inner, Vec::new())]);
        let mut state = self.0.lock();
        let previous = state.clone();
        let mut contours = previous
            .as_ref()
            .map_or_else(Vec::new, |chain| chain.contours.to_vec());
        ensure!(
            contours.len() < MAX_CONTOUR_DEPTH,
            "contour depth budget exceeded"
        );
        contours.push(band);
        let clip = previous
            .as_ref()
            .map_or(clip, |chain| clip.intersect(&chain.clip));
        *state = Some(Arc::new(ClipChain {
            contours: contours.into(),
            clip,
            effect: None,
        }));
        Ok(ContourScopeGuard {
            state: self.0.clone(),
            previous,
        })
    }
    pub(crate) fn custody(&self) -> ContourCustody {
        self.0.lock().clone()
    }
    pub(crate) fn clear(&self) {
        *self.0.lock() = None;
    }
}

#[derive(Clone)]
pub(crate) struct RasterMask {
    origin: Point<ScaledPixels>,
    width: u32,
    height: u32,
    alpha: Arc<[u8]>,
    shadow_samples: usize,
}
fn raster(chain: &ClipChain) -> Result<RasterMask> {
    raster_cancellable(chain, None)
}
fn raster_cancellable(
    chain: &ClipChain,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<RasterMask> {
    let bounds = chain.bounds();
    if bounds.is_empty() {
        return Ok(RasterMask {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            width: 1,
            height: 1,
            alpha: Arc::from([0_u8]),
            shadow_samples: 0,
        });
    }
    let origin = point(
        ScaledPixels(bounds.origin.x.0.floor()),
        ScaledPixels(bounds.origin.y.0.floor()),
    );
    let width = (bounds.right().0.ceil() - origin.x.0) as f64;
    let height = (bounds.bottom().0.ceil() - origin.y.0) as f64;
    ensure!(
        width.is_finite()
            && height.is_finite()
            && width >= 1.
            && height >= 1.
            && width <= 4096.
            && height <= 4096.,
        "contour raster dimension budget exceeded"
    );
    let (width, height) = (width as u32, height as u32);
    ensure!(
        width as usize * height as usize <= MAX_MASK_PIXELS,
        "contour raster pixel budget exceeded"
    );
    let mut mask = tiny_skia::Mask::new(width, height).context("contour mask allocation failed")?;
    for (index, contour) in chain.contours.iter().enumerate() {
        ensure!(!is_canceled(cancel), "contour preparation superseded");
        let path = raster_path(contour, origin)?;
        if index == 0 {
            mask.fill_path(
                &path,
                tiny_skia::FillRule::EvenOdd,
                true,
                tiny_skia::Transform::identity(),
            );
        } else {
            mask.intersect_path(
                &path,
                tiny_skia::FillRule::EvenOdd,
                true,
                tiny_skia::Transform::identity(),
            );
        }
    }
    let shadow_samples = if let Some(effect) = chain.effect {
        apply_inner_shadow(
            &mut mask,
            chain.contours.last().context("missing shadow outline")?,
            origin,
            effect,
            cancel,
        )?
    } else {
        0
    };
    Ok(RasterMask {
        origin,
        width,
        height,
        alpha: mask.data().into(),
        shadow_samples,
    })
}

fn is_canceled(cancel: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
}

fn raster_path(contour: &ScaledContour, origin: Point<ScaledPixels>) -> Result<tiny_skia::Path> {
    let mut builder = tiny_skia::PathBuilder::new();
    append_raster_ring(&mut builder, contour, origin);
    for hole in contour.holes.iter() {
        append_raster_ring(&mut builder, hole, origin);
    }
    builder.finish().context("contour raster path unavailable")
}
fn append_raster_ring(
    builder: &mut tiny_skia::PathBuilder,
    contour: &ScaledContour,
    origin: Point<ScaledPixels>,
) {
    builder.move_to(
        contour.points[0].x.0 - origin.x.0,
        contour.points[0].y.0 - origin.y.0,
    );
    if let Some(segments) = &contour.segments {
        for segment in segments.iter() {
            match segment {
                ScaledSegment::LineTo(to) => {
                    builder.line_to(to.x.0 - origin.x.0, to.y.0 - origin.y.0)
                }
                ScaledSegment::CubicTo(a, b, to) => builder.cubic_to(
                    a.x.0 - origin.x.0,
                    a.y.0 - origin.y.0,
                    b.x.0 - origin.x.0,
                    b.y.0 - origin.y.0,
                    to.x.0 - origin.x.0,
                    to.y.0 - origin.y.0,
                ),
            }
        }
    } else {
        for p in &contour.points[1..] {
            builder.line_to(p.x.0 - origin.x.0, p.y.0 - origin.y.0);
        }
    }
    builder.close();
}

fn apply_inner_shadow(
    mask: &mut tiny_skia::Mask,
    target: &ScaledContour,
    origin: Point<ScaledPixels>,
    effect: InnerShadowMask,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<usize> {
    let sigma = effect.blur_radius / 2.;
    let radius = (3. * sigma).ceil() as usize;
    let padding = radius + effect.offset.x.0.abs().max(effect.offset.y.0.abs()).ceil() as usize + 1;
    let width = mask.width() as usize + 2 * padding;
    let height = mask.height() as usize + 2 * padding;
    let pixels = width
        .checked_mul(height)
        .context("contour shadow dimensions overflow")?;
    let mut work = pixels
        .checked_mul(2)
        .context("contour shadow work overflow")?;
    ensure!(
        width <= 4096 && height <= 4096 && pixels <= MAX_MASK_PIXELS && work <= MAX_SHADOW_SAMPLES,
        "contour shadow work budget exceeded"
    );
    let shifted_origin = point(
        ScaledPixels(origin.x.0 - padding as f32),
        ScaledPixels(origin.y.0 - padding as f32),
    );
    let mut outline = tiny_skia::Mask::new(width as u32, height as u32)
        .context("shadow mask allocation failed")?;
    outline.fill_path(
        &raster_path(target, shifted_origin)?,
        tiny_skia::FillRule::EvenOdd,
        true,
        tiny_skia::Transform::identity(),
    );
    let (blurred, gaussian_work) = crate::contour_gaussian::Gaussian::new(sigma)
        .and_then(|kernel| {
            kernel.inverse_cancellable(outline.data(), width, height, MAX_SHADOW_SAMPLES, || {
                is_canceled(cancel)
            })
        })
        .map_err(anyhow::Error::msg)?;
    work = gaussian_work;
    let output_width = mask.width() as usize;
    for (index, alpha) in mask.data_mut().iter_mut().enumerate() {
        if index % output_width == 0 {
            ensure!(!is_canceled(cancel), "contour preparation superseded");
        }
        let x = (index % output_width + padding) as f32 - effect.offset.x.0;
        let y = (index / output_width + padding) as f32 - effect.offset.y.0;
        let (ix, iy) = (x.floor() as usize, y.floor() as usize);
        ensure!(
            ix + 1 < width && iy + 1 < height,
            "shadow sample outside bounded halo"
        );
        let (fx, fy) = (x.fract(), y.fract());
        let top = blurred[iy * width + ix] * (1. - fx) + blurred[iy * width + ix + 1] * fx;
        let bottom =
            blurred[(iy + 1) * width + ix] * (1. - fx) + blurred[(iy + 1) * width + ix + 1] * fx;
        *alpha = (f32::from(*alpha) * (top * (1. - fy) + bottom * fy).clamp(0., 1.)).round() as u8;
    }
    Ok(work)
}

#[derive(Default)]
struct MaskCache {
    entries: VecDeque<(Arc<ClipChain>, RasterMask)>,
    bytes: usize,
}
impl MaskCache {
    fn get(&mut self, chain: &Arc<ClipChain>) -> Result<(RasterMask, bool)> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|(key, _)| key.as_ref() == chain.as_ref())
        {
            let entry = self
                .entries
                .remove(index)
                .expect("known bounded cache index");
            let mask = entry.1.clone();
            self.entries.push_back(entry);
            return Ok((mask, true));
        }
        let mask = raster(chain)?;
        self.store(chain.clone(), mask.clone())?;
        Ok((mask, false))
    }
    fn store(&mut self, chain: Arc<ClipChain>, mask: RasterMask) -> Result<()> {
        ensure!(
            mask.alpha.len() <= MAX_MASK_BYTES,
            "contour cache item exceeds byte budget"
        );
        while self.entries.len() >= MAX_CACHE_ENTRIES
            || self.bytes + mask.alpha.len() > MAX_MASK_BYTES
        {
            let (_, removed) = self
                .entries
                .pop_front()
                .context("contour cache accounting failure")?;
            self.bytes -= removed.alpha.len();
        }
        self.bytes += mask.alpha.len();
        self.entries.push_back((chain, mask));
        Ok(())
    }
}

/// State of the exact geometry requested by the current candidate frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContourPreparationStatus {
    /// Every requested coverage mask is prepared for this frame.
    Ready,
    /// Bounded background work is outstanding; this frame cannot be activated.
    Pending,
    /// Actual preparation failed. The frame cannot be activated or presented.
    Failed(String),
}
#[derive(Debug)]
pub(crate) struct ContourPreparing;
impl std::fmt::Display for ContourPreparing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("contour preparation pending")
    }
}
impl std::error::Error for ContourPreparing {}

/// Counts real preparation work; callers must measure frame/GPU latency before
/// making a fluidity claim. Cache reuse does not prove rendered acceptance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContourMaskMetrics {
    /// Unique coverage masks referenced by the current scene.
    pub masks: usize,
    /// Masks reused from the bounded geometry cache.
    pub cache_hits: usize,
    /// Coverage pixels newly rasterized while preparing the scene.
    pub raster_pixels: usize,
    /// Packed header, metadata and alpha bytes prepared for upload.
    pub packed_bytes: usize,
    /// Classified coverage pixels plus Gaussian taps for newly prepared shadows.
    pub shadow_samples: usize,
}

pub(crate) struct ContourMaskAtlas {
    words: Vec<u32>,
    ids: Vec<Arc<ClipChain>>,
    cache: Arc<Mutex<MaskCache>>,
    worker: Option<Arc<MaskWorker>>,
    epoch: u64,
    pending: bool,
    error: Option<String>,
    metrics: ContourMaskMetrics,
}
impl Default for ContourMaskAtlas {
    fn default() -> Self {
        let mut words = vec![0; MASK_TABLE_WORDS];
        words[0] = MASK_TABLE_WORDS as u32;
        Self {
            words,
            ids: Vec::new(),
            cache: Arc::default(),
            worker: None,
            epoch: 0,
            pending: false,
            error: None,
            metrics: ContourMaskMetrics {
                packed_bytes: MASK_TABLE_WORDS * 4,
                ..Default::default()
            },
        }
    }
}
impl ContourMaskAtlas {
    pub(crate) fn clear(&mut self) {
        self.words.clear();
        self.words.resize(MASK_TABLE_WORDS, 0);
        self.words[0] = MASK_TABLE_WORDS as u32;
        self.ids.clear();
        self.error = None;
        self.pending = false;
        self.metrics = ContourMaskMetrics {
            packed_bytes: MASK_TABLE_WORDS * 4,
            ..Default::default()
        };
    }
    pub(crate) fn error(&self) -> Option<&str> {
        self.error
            .as_deref()
            .or(self.pending.then_some("contour preparation pending"))
    }
    pub(crate) fn status(&self) -> ContourPreparationStatus {
        match &self.error {
            Some(error) => ContourPreparationStatus::Failed(error.clone()),
            None if self.pending => ContourPreparationStatus::Pending,
            None => ContourPreparationStatus::Ready,
        }
    }
    pub(crate) fn use_worker(&mut self, worker: Arc<MaskWorker>) {
        self.worker = Some(worker);
        self.cache = Arc::default();
    }
    pub(crate) fn hit_region(
        &mut self,
        chain: Arc<ClipChain>,
        scale: f32,
    ) -> Result<ContourHitRegion> {
        if let Some(worker) = &self.worker
            && chain.analytic_terms().is_none()
            && worker.lookup(&chain, self.epoch)?.is_none()
        {
            self.pending = true;
        }
        Ok(ContourHitRegion {
            chain,
            scale,
            worker: self.worker.clone(),
            local_cache: self.cache.clone(),
        })
    }
    pub(crate) fn current_region(&self, chain: Arc<ClipChain>, scale: f32) -> ContourHitRegion {
        ContourHitRegion {
            chain,
            scale,
            worker: self.worker.clone(),
            local_cache: self.cache.clone(),
        }
    }
    pub(crate) fn begin_frame(&mut self) {
        if let Some(worker) = &self.worker {
            self.epoch = worker.begin_frame();
        }
    }
    pub(crate) fn finish_frame(&self) -> Option<(Arc<MaskWorker>, u64)> {
        self.worker
            .as_ref()
            .map(|worker| (worker.clone(), worker.finish_frame(self.epoch)))
    }
    pub(crate) fn mark_pending(&mut self) {
        self.pending = true;
    }
    pub(crate) fn fail(&mut self, error: impl std::fmt::Display) {
        self.error.get_or_insert_with(|| error.to_string());
    }
    pub(crate) fn metrics(&self) -> ContourMaskMetrics {
        self.metrics
    }
    pub(crate) fn resolve(&mut self, custody: &ContourCustody) -> Result<u32> {
        ensure!(self.error.is_none(), "contour frame already failed");
        let Some(chain) = custody else {
            return Ok(0);
        };
        if let Some(index) = self
            .ids
            .iter()
            .position(|known| known.as_ref() == chain.as_ref())
        {
            return Ok(index as u32 + 1);
        }
        ensure!(
            self.ids.len() < MAX_MASKS,
            "contour frame mask budget exceeded"
        );
        if let Some(terms) = chain.analytic_terms() {
            ensure!(
                (self.words.len() + terms.len() * analytic::TERM_WORDS) * 4 <= MAX_MASK_BYTES,
                "contour frame byte budget exceeded"
            );
            let offset = self.words.len();
            for term in &terms {
                self.words.extend_from_slice(term);
            }
            let record = MASK_HEADER_WORDS + self.ids.len() * MASK_RECORD_WORDS;
            self.words[record..record + MASK_RECORD_WORDS].copy_from_slice(&[
                offset as u32,
                terms.len() as u32,
                0,
                0,
                0,
                0,
                analytic::ANALYTIC_TAG,
                0,
            ]);
            self.ids.push(chain.clone());
            self.metrics.masks = self.ids.len();
            self.metrics.packed_bytes = self.words.len() * 4;
            self.words[0] = self.words.len() as u32;
            self.words[1] = self.ids.len() as u32;
            return Ok(self.ids.len() as u32);
        }
        let (mask, hit) = if let Some(worker) = &self.worker {
            match worker.lookup(chain, self.epoch)? {
                Some(ready) => ready,
                None => {
                    self.pending = true;
                    return Err(ContourPreparing.into());
                }
            }
        } else {
            self.cache.lock().get(chain)?
        };
        let packed_len = mask.alpha.len().div_ceil(4);
        ensure!(
            (self.words.len() + packed_len) * 4 <= MAX_MASK_BYTES,
            "contour frame byte budget exceeded"
        );
        let offset = self.words.len();
        // The complete payload size is already validated. Reserve it once rather
        // than growing geometrically while packing individual four-byte words.
        self.words.reserve_exact(packed_len);
        #[cfg(target_endian = "little")]
        {
            self.words.resize(offset + packed_len, 0);
            // SAFETY: the resized, initialized u32 tail contains at least
            // mask.alpha.len() bytes. Viewing it as u8 requires no alignment;
            // every resulting u32 bit pattern is valid. The borrow cannot
            // outlive words or alias the independently owned alpha allocation.
            // Zero initialization preserves the partial final word's padding.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    self.words[offset..].as_mut_ptr().cast::<u8>(),
                    mask.alpha.len(),
                )
            };
            bytes.copy_from_slice(&mask.alpha);
        }
        #[cfg(target_endian = "big")]
        for bytes in mask.alpha.chunks(4) {
            let mut word = [0; 4];
            word[..bytes.len()].copy_from_slice(bytes);
            self.words.push(u32::from_le_bytes(word));
        }
        let record = MASK_HEADER_WORDS + self.ids.len() * MASK_RECORD_WORDS;
        self.words[record..record + MASK_RECORD_WORDS].copy_from_slice(&[
            mask.origin.x.0.to_bits(),
            mask.origin.y.0.to_bits(),
            mask.width,
            mask.height,
            offset as u32,
            mask.alpha.len() as u32,
            0,
            0,
        ]);
        self.ids.push(chain.clone());
        self.metrics.masks = self.ids.len();
        self.metrics.cache_hits += usize::from(hit);
        if !hit {
            self.metrics.raster_pixels += mask.alpha.len();
            self.metrics.shadow_samples += mask.shadow_samples;
        }
        self.metrics.packed_bytes = self.words.len() * 4;
        self.words[0] = self.words.len() as u32;
        self.words[1] = self.ids.len() as u32;
        Ok(self.ids.len() as u32)
    }
    pub(crate) fn words(&self) -> &[u32] {
        &self.words
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::px;
    fn rectangle(x: f32, y: f32, w: f32, h: f32) -> PaintContour {
        PaintContour::from_polygon(vec![
            point(px(x), px(y)),
            point(px(x + w), px(y)),
            point(px(x + w), px(y + h)),
            point(px(x), px(y + h)),
        ])
        .unwrap()
    }
    fn clip() -> Bounds<ScaledPixels> {
        Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(100.), ScaledPixels(100.)),
        )
    }
    #[test]
    fn invalid_and_crossing_geometry_is_refused() {
        for points in [
            vec![],
            vec![point(px(0.), px(0.)); 3],
            vec![
                point(px(0.), px(0.)),
                point(px(2.), px(2.)),
                point(px(0.), px(2.)),
                point(px(2.), px(0.)),
            ],
            vec![
                point(px(f32::NAN), px(0.)),
                point(px(2.), px(2.)),
                point(px(0.), px(2.)),
            ],
        ] {
            assert!(PaintContour::from_polygon(points).is_err());
        }
    }
    #[test]
    fn scope_unwind_restores_parent_and_enforces_depth() {
        let scope = ContourScope::default();
        let contour = rectangle(0., 0., 20., 20.);
        let outer = scope.push(&contour, 1., clip()).unwrap();
        let parent = scope.custody();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _child = scope.push(&contour, 1., clip()).unwrap();
            panic!("fixture");
        }));
        assert!(outcome.is_err());
        assert_eq!(scope.custody(), parent);
        let mut guards = Vec::new();
        for _ in 1..MAX_CONTOUR_DEPTH {
            guards.push(scope.push(&contour, 1., clip()).unwrap());
        }
        assert!(scope.push(&contour, 1., clip()).is_err());
        while let Some(guard) = guards.pop() {
            drop(guard);
        }
        drop(outer);
        assert!(scope.custody().is_none());
    }
    #[test]
    fn packed_mask_uses_actual_geometry_and_replay_reassigns_ids() {
        let scope = ContourScope::default();
        let contour = rectangle(1., 2., 8., 6.);
        let _guard = scope.push(&contour, 1., clip()).unwrap();
        let custody = scope.custody();
        let mut atlas = ContourMaskAtlas::default();
        assert_eq!(atlas.resolve(&custody).unwrap(), 1);
        let words = atlas.words();
        assert_eq!(f32::from_bits(words[4]), 1.);
        assert_eq!(f32::from_bits(words[5]), 2.);
        assert_eq!((words[6], words[7], words[9]), (8, 6, 48));
        assert_eq!(words[words[8] as usize], u32::MAX);
        atlas.clear();
        assert_eq!(atlas.resolve(&custody).unwrap(), 1);
        assert_eq!(atlas.metrics().cache_hits, 1);
        assert_eq!(atlas.resolve(&None).unwrap(), 0);
    }
    #[test]
    fn fresh_atlas_packing_does_not_overallocate_the_frame_payload() {
        let scope = ContourScope::default();
        let _guard = scope
            .push(&rectangle(0., 0., 100., 100.), 1., clip())
            .unwrap();
        let mut atlas = ContourMaskAtlas::default();
        atlas.resolve(&scope.custody()).unwrap();
        assert_eq!(atlas.words.len(), MASK_TABLE_WORDS + 2500);
        assert_eq!(
            atlas.words.capacity(),
            atlas.words.len(),
            "one known-size payload must not trigger geometric Vec growth"
        );
    }

    #[test]
    fn packed_alpha_matches_scalar_reference_including_every_partial_word() {
        for width in 1..=17 {
            let scope = ContourScope::default();
            let _guard = scope
                .push(&rectangle(0.25, 0.25, width as f32, 2.25), 1., clip())
                .unwrap();
            let custody = scope.custody();
            let mask = raster(custody.as_ref().unwrap()).unwrap();
            let reference: Vec<u32> = mask
                .alpha
                .chunks(4)
                .map(|bytes| {
                    let mut word = [0; 4];
                    word[..bytes.len()].copy_from_slice(bytes);
                    u32::from_le_bytes(word)
                })
                .collect();
            let mut atlas = ContourMaskAtlas::default();
            atlas.resolve(&custody).unwrap();
            assert_eq!(&atlas.words()[MASK_TABLE_WORDS..], reference.as_slice());
            let cold = atlas.words().to_vec();
            atlas.clear();
            atlas.resolve(&custody).unwrap();
            assert_eq!(atlas.words(), cold.as_slice());
            assert_eq!(atlas.metrics().cache_hits, 1);
        }
    }

    // CPU microbenchmark of the existing retina ambient fixture, not app/frame latency.
    #[test]
    #[ignore = "explicit same-host contour packing microbenchmark"]
    fn benchmark_retina_ambient_cached_packing() {
        let scope = ContourScope::default();
        let bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(1056.), ScaledPixels(1632.)),
        );
        let _guard = scope
            .push_inner_shadow(
                &rectangle(0., 0., 528., 816.),
                &ContourInnerShadow {
                    color: crate::hsla(0., 0., 0., 0.5),
                    blur_radius: px(8.),
                    offset: point(px(0.), px(4.)),
                },
                2.,
                bounds,
            )
            .unwrap();
        let custody = scope.custody();
        let mut atlas = ContourMaskAtlas::default();
        atlas.resolve(&custody).unwrap();
        let reference = atlas.words().to_vec();
        for sample in 0..9 {
            let start = std::time::Instant::now();
            for _ in 0..16 {
                atlas.clear();
                atlas.resolve(std::hint::black_box(&custody)).unwrap();
                std::hint::black_box(atlas.words());
            }
            eprintln!(
                "CPU_MICROBENCH cached_retina sample={sample} ns_per_resolve={}",
                start.elapsed().as_nanos() / 16
            );
            assert_eq!(atlas.words(), reference.as_slice());
            assert_eq!(atlas.metrics().raster_pixels, 0);
            assert_eq!(atlas.metrics().shadow_samples, 0);
        }
        let checksum = atlas
            .words()
            .iter()
            .fold(0xcbf29ce484222325_u64, |hash, word| {
                word.to_le_bytes().iter().fold(hash, |hash, byte| {
                    (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
                })
            });
        eprintln!(
            "CPU_MICROBENCH packed_words={} checksum={checksum:016x}",
            atlas.words().len()
        );
        if let Some(path) = std::env::var_os("OUROS_CONTOUR_PACKING_DUMP") {
            let bytes: Vec<u8> = atlas
                .words()
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect();
            std::fs::write(path, bytes).unwrap();
        }
    }

    #[test]
    fn nested_masks_intersect_and_excessive_raster_fails_closed() {
        let scope = ContourScope::default();
        let mut atlas = ContourMaskAtlas::default();
        let _a = scope
            .push(&rectangle(1., 1., 20., 20.), 1., clip())
            .unwrap();
        let _b = scope
            .push(&rectangle(5., 7., 20., 20.), 1., clip())
            .unwrap();
        assert_eq!(atlas.resolve(&scope.custody()).unwrap(), 1);
        assert_eq!((atlas.words()[6], atlas.words()[7]), (16, 14));
        let other = ContourScope::default();
        let bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(10000.), ScaledPixels(10000.)),
        );
        let _guard = other
            .push(&rectangle(0., 0., 9000., 9000.), 1., bounds)
            .unwrap();
        let error = atlas.resolve(&other.custody()).unwrap_err();
        atlas.fail(error);
        assert!(atlas.error().is_some());
        assert!(atlas.resolve(&None).is_err());
    }

    #[test]
    fn inverse_outline_shadow_moves_and_never_creates_a_crop_edge() {
        let target = rectangle(0., 0., 20., 20.);
        let shadow = ContourInnerShadow {
            color: crate::hsla(0., 0., 0., 0.55),
            blur_radius: px(0.),
            offset: point(px(0.), px(2.)),
        };
        let scope = ContourScope::default();
        let guard = scope
            .push_inner_shadow(&target, &shadow, 1., clip())
            .unwrap();
        let mask = raster(scope.custody().as_ref().unwrap()).unwrap();
        assert_eq!(mask.alpha[10], 255);
        assert_eq!(mask.alpha[20 + 10], 255);
        assert_eq!(mask.alpha[40 + 10], 0);
        drop(guard);
        let _parent = scope
            .push(&rectangle(8., 0., 12., 20.), 1., clip())
            .unwrap();
        let _shadow = scope
            .push_inner_shadow(
                &target,
                &ContourInnerShadow {
                    blur_radius: px(4.),
                    offset: point(px(0.), px(0.)),
                    ..shadow
                },
                1.,
                clip(),
            )
            .unwrap();
        let cropped = raster(scope.custody().as_ref().unwrap()).unwrap();
        assert_eq!(cropped.origin.x, ScaledPixels(8.));
        assert_eq!(
            cropped.alpha[10 * 12],
            0,
            "parent crop must not become a shadow edge"
        );
        assert!(
            cropped.alpha[10 * 12 + 11] > 80,
            "actual right outline receives the blur"
        );
        assert!(cropped.shadow_samples > 0);
    }

    #[test]
    fn shadow_cache_distinguishes_source_parameters_and_refuses_excess_work() {
        let scope = ContourScope::default();
        let mut atlas = ContourMaskAtlas::default();
        let target = rectangle(0., 0., 20., 20.);
        let shadow = ContourInnerShadow {
            color: crate::hsla(0., 0., 0., 0.55),
            blur_radius: px(4.),
            offset: point(px(0.), px(2.)),
        };
        let guard = scope
            .push_inner_shadow(&target, &shadow, 1., clip())
            .unwrap();
        assert_eq!(atlas.resolve(&scope.custody()).unwrap(), 1);
        drop(guard);
        let guard = scope
            .push_inner_shadow(
                &target,
                &ContourInnerShadow {
                    offset: point(px(0.), px(1.)),
                    ..shadow
                },
                1.,
                clip(),
            )
            .unwrap();
        assert_eq!(atlas.resolve(&scope.custody()).unwrap(), 2);
        drop(guard);
        assert!(
            scope
                .push_inner_shadow(
                    &target,
                    &ContourInnerShadow {
                        blur_radius: px(65.),
                        ..shadow
                    },
                    1.,
                    clip()
                )
                .is_err()
        );
        let large = rectangle(0., 0., 2000., 2000.);
        let bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(2000.), ScaledPixels(2000.)),
        );
        let _guard = scope
            .push_inner_shadow(
                &large,
                &ContourInnerShadow {
                    blur_radius: px(64.),
                    ..shadow
                },
                1.,
                bounds,
            )
            .unwrap();
        assert!(raster(scope.custody().as_ref().unwrap()).is_err());
    }

    #[test]
    fn even_odd_hole_and_its_shadow_survive_scene_replay() {
        let outer = rectangle(0., 0., 40., 40.);
        let hole = rectangle(10., 10., 20., 20.);
        let compound = PaintContour::with_holes(&outer, vec![hole]).unwrap();
        let scope = ContourScope::default();
        let guard = scope.push(&compound, 1., clip()).unwrap();
        let mask = raster(scope.custody().as_ref().unwrap()).unwrap();
        assert_eq!(mask.alpha[5 * 40 + 5], 255);
        assert_eq!(mask.alpha[20 * 40 + 20], 0);
        drop(guard);
        let _guard = scope
            .push_inner_shadow(
                &compound,
                &ContourInnerShadow {
                    color: crate::hsla(0., 0., 0., 0.5),
                    blur_radius: px(4.),
                    offset: point(px(0.), px(0.)),
                },
                1.,
                clip(),
            )
            .unwrap();
        let shaded = raster(scope.custody().as_ref().unwrap()).unwrap();
        assert_eq!(
            shaded.alpha[20 * 40 + 20],
            0,
            "hole remains transparent under shadow"
        );
        assert!(
            shaded.alpha[20 * 40 + 9] > 80,
            "actual sheet-hole lip receives shadow"
        );
        let mut previous = crate::Scene::default();
        let quad = crate::Quad {
            bounds: clip(),
            content_mask: crate::ContentMask { bounds: clip() },
            ..Default::default()
        };
        {
            let _guard = previous.contour_scope.push(&compound, 1., clip()).unwrap();
            previous.insert_primitive(quad);
        }
        let mut next = crate::Scene::default();
        next.replay(0..previous.len(), &previous);
        assert_eq!(next.contour_mask_words(), previous.contour_mask_words());
    }

    #[test]
    fn gradient_stroke_mesh_has_disjoint_bands_and_keeps_uncropped_reference() {
        let outline = rectangle(0.25, 0.25, 39.5, 39.5);
        let reference = Bounds::new(point(px(0.), px(0.)), size(px(40.), px(40.)));
        let clip = Bounds::new(point(px(0.), px(10.)), size(px(40.), px(20.)));
        let stops = [
            ContourGradientStop {
                position: 0.,
                color: crate::hsla(0., 0., 1., 0.2),
            },
            ContourGradientStop {
                position: 0.25,
                color: crate::hsla(0., 0., 1., 0.07),
            },
            ContourGradientStop {
                position: 0.75,
                color: crate::hsla(0., 0., 1., 0.07),
            },
            ContourGradientStop {
                position: 1.,
                color: crate::hsla(0., 0., 0., 0.4),
            },
        ];
        let paths = outline
            .stroke_gradient_paths(px(0.5), reference, clip, &stops)
            .unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].0.bounds.origin.y, px(10.));
        assert_eq!(paths[0].0.bounds.size.height, px(20.));
        assert!(
            paths[0]
                .0
                .vertices
                .iter()
                .all(|v| v.xy_position.y >= px(10.) && v.xy_position.y <= px(30.))
        );
        let cut = Bounds::new(point(px(0.), px(15.)), size(px(40.), px(10.)));
        let paths = outline
            .stroke_gradient_paths(px(0.5), reference, cut, &stops)
            .unwrap();
        assert_eq!(
            paths[0].0.bounds.origin.y,
            px(10.),
            "crop must retain source band reference"
        );
        assert!(
            paths[0]
                .0
                .vertices
                .iter()
                .all(|v| v.xy_position.y >= px(15.) && v.xy_position.y <= px(25.))
        );
        let all = outline
            .stroke_gradient_paths(px(0.5), reference, reference, &stops)
            .unwrap();
        let area = |vertices: &[crate::PathVertex<Pixels>]| {
            vertices
                .chunks_exact(3)
                .map(|v| {
                    ((v[1].xy_position.x.0 - v[0].xy_position.x.0)
                        * (v[2].xy_position.y.0 - v[0].xy_position.y.0)
                        - (v[1].xy_position.y.0 - v[0].xy_position.y.0)
                            * (v[2].xy_position.x.0 - v[0].xy_position.x.0))
                        .abs()
                        / 2.
                })
                .sum::<f32>()
        };
        let total = all
            .iter()
            .map(|(path, _)| area(&path.vertices))
            .sum::<f32>();
        assert!(
            (total - area(&outline.stroke_path(px(0.5)).unwrap().vertices)).abs() < 0.001,
            "splitting actual triangles must neither lose nor duplicate stroke area"
        );
    }

    #[test]
    fn retina_ambient_shadow_is_bounded_and_reuses_prepared_mask() {
        let scope = ContourScope::default();
        let bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(1056.), ScaledPixels(1632.)),
        );
        let _guard = scope
            .push_inner_shadow(
                &rectangle(0., 0., 528., 816.),
                &ContourInnerShadow {
                    color: crate::hsla(0., 0., 0., 0.5),
                    blur_radius: px(8.),
                    offset: point(px(0.), px(4.)),
                },
                2.,
                bounds,
            )
            .unwrap();
        let mut atlas = ContourMaskAtlas::default();
        let start = std::time::Instant::now();
        atlas.resolve(&scope.custody()).unwrap();
        let cold = start.elapsed();
        let work = atlas.metrics().shadow_samples;
        assert!(work <= MAX_SHADOW_SAMPLES);
        atlas.clear();
        let start = std::time::Instant::now();
        atlas.resolve(&scope.custody()).unwrap();
        eprintln!(
            "CPU fixture only: retina ambient cold={cold:?} cached={:?} work={work}",
            start.elapsed()
        );
        assert_eq!(atlas.metrics().cache_hits, 1);
        assert_eq!(atlas.metrics().shadow_samples, 0);
    }

    #[test]
    fn scene_replay_remaps_mask_ids_and_retains_original_geometry() {
        let target = rectangle(1., 2., 8., 6.);
        let mut previous = crate::Scene::default();
        let bounds = Bounds::new(
            point(ScaledPixels(0.), ScaledPixels(0.)),
            size(ScaledPixels(50.), ScaledPixels(50.)),
        );
        let quad = crate::Quad {
            bounds,
            content_mask: crate::ContentMask { bounds },
            ..Default::default()
        };
        {
            let _guard = previous.contour_scope.push(&target, 1., clip()).unwrap();
            previous.insert_primitive(quad.clone());
        }
        assert_eq!(previous.quads[0].contour_clip, 1);
        let mut next = crate::Scene::default();
        {
            let _guard = next
                .contour_scope
                .push(&rectangle(20., 20., 10., 10.), 1., clip())
                .unwrap();
            next.insert_primitive(quad);
        }
        next.replay(0..previous.len(), &previous);
        assert_eq!(next.quads[1].contour_clip, 2);
        let record = MASK_HEADER_WORDS + MASK_RECORD_WORDS;
        assert_eq!(f32::from_bits(next.contour_mask_words()[record]), 1.);
        assert_eq!(f32::from_bits(next.contour_mask_words()[record + 1]), 2.);
        assert_eq!(next.contour_mask_words()[1], 2);
        assert!(next.contour_mask_error().is_none());
    }
    #[test]
    fn native_outline_export_preserves_original_cubic_coefficients_and_holes() {
        let segments = vec![
            ContourSegment::CubicTo(
                point(crate::px(0.), crate::px(90.)),
                point(crate::px(100.), crate::px(90.)),
                point(crate::px(100.), crate::px(0.)),
            ),
            ContourSegment::LineTo(point(crate::px(100.), crate::px(-10.))),
            ContourSegment::LineTo(point(crate::px(0.), crate::px(-10.))),
        ];
        let outer = PaintContour::from_closed_segments(
            point(crate::px(0.), crate::px(0.)),
            segments.clone(),
        )
        .unwrap();
        let hole = PaintContour::from_polygon(vec![
            point(crate::px(20.), crate::px(0.)),
            point(crate::px(30.), crate::px(0.)),
            point(crate::px(30.), crate::px(10.)),
            point(crate::px(20.), crate::px(10.)),
        ])
        .unwrap();
        let compound = PaintContour::with_holes(&outer, vec![hole.clone()]).unwrap();
        assert_eq!(compound.segments(), Some(segments.as_slice()));
        assert_eq!(compound.holes().len(), 1);
        assert_eq!(compound.holes()[0].points(), hole.points());
        assert_eq!(compound.holes()[0].segments(), None);
        assert!(compound.holes()[0].holes().is_empty());
    }
}
