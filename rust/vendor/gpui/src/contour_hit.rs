//! The same immutable source contour custody for prepaint and hit testing.
use super::{ClipChain, MaskCache, MaskWorker, RasterMask, ScaledContour, ScaledSegment};
use crate::{Bounds, Pixels, Point, ScaledPixels};
use anyhow::{Result, ensure};
use parking_lot::Mutex;
use std::sync::Arc;

/// One exact device-space coefficient from the captured paint/prepaint chain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContourGeometrySegment {
    /// Original straight segment endpoint.
    LineTo(Point<ScaledPixels>),
    /// Original cubic controls and endpoint after the actual frame scale.
    CubicTo(
        Point<ScaledPixels>,
        Point<ScaledPixels>,
        Point<ScaledPixels>,
    ),
}
/// Immutable device-space outline and exact even-odd holes. Cubics are never
/// replaced with topology samples when exporting to a native child adapter.
#[derive(Clone, Debug, PartialEq)]
pub struct ContourGeometryOutline {
    /// Actual starting point, in device coordinates.
    pub start: Point<ScaledPixels>,
    /// Original coefficients; closure from the last endpoint to start is implicit.
    pub segments: Arc<[ContourGeometrySegment]>,
    /// Exact source-owned holes in the same coordinate system.
    pub holes: Arc<[ContourGeometryOutline]>,
}
/// Geometry only from an actual captured full contour chain. It does not
/// certify mask preparation, native child properties, pixels or accessibility.
#[derive(Clone, Debug, PartialEq)]
pub struct ContourGeometrySnapshot {
    /// The actual scale applied when the hit region was captured.
    pub scale_factor: f32,
    /// Current rectangular clip in device coordinates, including its origin.
    pub clip_bounds: Bounds<ScaledPixels>,
    /// Every active ancestor outline, in intersection order.
    pub contours: Arc<[ContourGeometryOutline]>,
}
/// Actual prepaint contour chain. This contains geometry only and does not
/// retain a text/controller/native view. Native WebView and accessibility
/// clients still need their own exact matching hit-test integration.
#[derive(Clone)]
pub struct ContourHitRegion {
    pub(super) chain: Arc<ClipChain>,
    pub(super) scale: f32,
    pub(super) worker: Option<Arc<MaskWorker>>,
    pub(super) local_cache: Arc<Mutex<MaskCache>>,
}
impl PartialEq for ContourHitRegion {
    fn eq(&self, other: &Self) -> bool {
        self.scale == other.scale && self.chain == other.chain
    }
}
impl std::fmt::Debug for ContourHitRegion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContourHitRegion")
            .field("depth", &self.chain.contours.len())
            .field("clip", &self.chain.clip)
            .field("scale", &self.scale)
            .finish()
    }
}
impl ContourHitRegion {
    /// Export the actual immutable full chain and rectangular clip. Native
    /// adapters divide these exact device coefficients by this observed scale;
    /// they must not reconstruct missing ancestors from the child's bounds.
    /// Publication still requires the owning frame's preparation status Ready.
    pub fn geometry_snapshot(&self) -> ContourGeometrySnapshot {
        fn outline(source: &ScaledContour) -> ContourGeometryOutline {
            let segments = if let Some(segments) = &source.segments {
                segments
                    .iter()
                    .map(|segment| match *segment {
                        ScaledSegment::LineTo(p) => ContourGeometrySegment::LineTo(p),
                        ScaledSegment::CubicTo(a, b, p) => ContourGeometrySegment::CubicTo(a, b, p),
                    })
                    .collect::<Vec<_>>()
            } else {
                source.points[1..]
                    .iter()
                    .copied()
                    .map(ContourGeometrySegment::LineTo)
                    .collect()
            };
            ContourGeometryOutline {
                start: source.points[0],
                segments: segments.into(),
                holes: source.holes.iter().map(outline).collect::<Vec<_>>().into(),
            }
        }
        ContourGeometrySnapshot {
            scale_factor: self.scale,
            clip_bounds: self.chain.clip,
            contours: self
                .chain
                .contours
                .iter()
                .map(outline)
                .collect::<Vec<_>>()
                .into(),
        }
    }
    /// Mathematical membership in all original polygons/cubic outlines and
    /// even-odd holes. No rounded radius or sampled polygon replaces a cubic.
    pub fn contains(&self, position: Point<Pixels>) -> bool {
        let scaled = position.scale(self.scale);
        self.chain.clip.contains(&scaled)
            && self
                .chain
                .contours
                .iter()
                .all(|contour| contains(contour, scaled))
    }
    /// Whether prepared nonzero AA coverage intersects this actual layout
    /// rectangle. Pending/missing preparation is an error, never rectangle-only
    /// visibility. Partial native AX bounds still need native hit-test support.
    pub fn coverage_intersects(&self, bounds: Bounds<Pixels>) -> Result<bool> {
        ensure!(
            bounds.origin.x.0.is_finite()
                && bounds.origin.y.0.is_finite()
                && bounds.size.width.0.is_finite()
                && bounds.size.height.0.is_finite(),
            "invalid semantic contour bounds"
        );
        if self.chain.analytic_terms().is_some() {
            let scaled = bounds.scale(self.scale).intersect(&self.chain.bounds());
            if scaled.is_empty() {
                return Ok(false);
            }
            const STEPS: usize = 8;
            for row in 0..=STEPS {
                for column in 0..=STEPS {
                    let p = crate::point(
                        ScaledPixels(
                            scaled.origin.x.0 + scaled.size.width.0 * column as f32 / STEPS as f32,
                        ),
                        ScaledPixels(
                            scaled.origin.y.0 + scaled.size.height.0 * row as f32 / STEPS as f32,
                        ),
                    );
                    if self.chain.analytic_coverage(p).unwrap_or(0.) > 0. {
                        return Ok(true);
                    }
                }
            }
            return Ok(false);
        }
        let mask = if let Some(worker) = &self.worker {
            worker.peek(&self.chain)?.ok_or(super::ContourPreparing)?
        } else {
            self.local_cache.lock().get(&self.chain)?.0
        };
        coverage_intersects(&mask, bounds.scale(self.scale))
    }
}
fn coverage_intersects(mask: &RasterMask, bounds: Bounds<ScaledPixels>) -> Result<bool> {
    if bounds.is_empty() {
        return Ok(false);
    }
    let left = (bounds.left().0 - mask.origin.x.0)
        .floor()
        .max(0.)
        .min(mask.width as f32) as usize;
    let right = (bounds.right().0 - mask.origin.x.0)
        .ceil()
        .max(0.)
        .min(mask.width as f32) as usize;
    let top = (bounds.top().0 - mask.origin.y.0)
        .floor()
        .max(0.)
        .min(mask.height as f32) as usize;
    let bottom = (bounds.bottom().0 - mask.origin.y.0)
        .ceil()
        .max(0.)
        .min(mask.height as f32) as usize;
    for y in top..bottom {
        if mask.alpha[y * mask.width as usize + left..y * mask.width as usize + right]
            .iter()
            .any(|&alpha| alpha != 0)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
fn contains(contour: &ScaledContour, p: Point<ScaledPixels>) -> bool {
    if !contour.bounds.contains(&p) {
        return false;
    }
    let mut crossings = 0_u32;
    let q = [f64::from(p.x.0), f64::from(p.y.0)];
    let coords = |p: Point<ScaledPixels>| [f64::from(p.x.0), f64::from(p.y.0)];
    if let Some(segments) = &contour.segments {
        let mut current = contour.points[0];
        for segment in segments.iter() {
            match *segment {
                ScaledSegment::LineTo(to) => {
                    if line(coords(current), coords(to), q, &mut crossings) {
                        return !contour.holes.iter().any(|hole| contains(hole, p));
                    }
                    current = to;
                }
                ScaledSegment::CubicTo(a, b, to) => {
                    if cubic(
                        [coords(current), coords(a), coords(b), coords(to)],
                        q,
                        &mut crossings,
                    ) {
                        return !contour.holes.iter().any(|hole| contains(hole, p));
                    }
                    current = to;
                }
            }
        }
        if line(
            coords(current),
            coords(contour.points[0]),
            q,
            &mut crossings,
        ) {
            return !contour.holes.iter().any(|hole| contains(hole, p));
        }
    } else {
        for index in 0..contour.points.len() {
            if line(
                coords(contour.points[index]),
                coords(contour.points[(index + 1) % contour.points.len()]),
                q,
                &mut crossings,
            ) {
                return !contour.holes.iter().any(|hole| contains(hole, p));
            }
        }
    }
    let mut inside = crossings % 2 == 1;
    for hole in contour.holes.iter() {
        if contains(hole, p) {
            inside = !inside;
        }
    }
    inside
}
fn line(a: [f64; 2], b: [f64; 2], p: [f64; 2], crossings: &mut u32) -> bool {
    let cross = (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
    if cross == 0.
        && p[0] >= a[0].min(b[0])
        && p[0] <= a[0].max(b[0])
        && p[1] >= a[1].min(b[1])
        && p[1] <= a[1].max(b[1])
    {
        return true;
    }
    if (a[1] > p[1]) != (b[1] > p[1]) && a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]) > p[0]
    {
        *crossings += 1;
    }
    false
}
fn evaluate(points: [[f64; 2]; 4], t: f64) -> [f64; 2] {
    let u = 1. - t;
    std::array::from_fn(|axis| {
        u * u * u * points[0][axis]
            + 3. * u * u * t * points[1][axis]
            + 3. * u * t * t * points[2][axis]
            + t * t * t * points[3][axis]
    })
}
fn cubic(points: [[f64; 2]; 4], p: [f64; 2], crossings: &mut u32) -> bool {
    let [a, b, c, d] = points.map(|q| q[1]);
    let (qa, qb, qc) = (
        3. * (-a + 3. * b - 3. * c + d),
        6. * (a - 2. * b + c),
        3. * (b - a),
    );
    let mut splits = vec![0., 1.];
    if qa == 0. {
        if qb != 0. {
            let t = -qc / qb;
            if t > 0. && t < 1. {
                splits.push(t);
            }
        }
    } else {
        let discriminant = qb * qb - 4. * qa * qc;
        if discriminant >= 0. {
            let root = discriminant.sqrt();
            for t in [(-qb - root) / (2. * qa), (-qb + root) / (2. * qa)] {
                if t > 0. && t < 1. {
                    splits.push(t);
                }
            }
        }
    }
    splits.sort_by(f64::total_cmp);
    splits.dedup();
    for range in splits.windows(2) {
        let (mut lo, mut hi) = (range[0], range[1]);
        let (left, right) = (evaluate(points, lo), evaluate(points, hi));
        if (left[1] > p[1]) == (right[1] > p[1]) {
            continue;
        }
        let increasing = right[1] > left[1];
        for _ in 0..48 {
            let middle = (lo + hi) * 0.5;
            if (evaluate(points, middle)[1] < p[1]) == increasing {
                lo = middle;
            } else {
                hi = middle;
            }
        }
        let x = evaluate(points, (lo + hi) * 0.5)[0];
        if (x - p[0]).abs() <= f64::EPSILON * 16. * x.abs().max(p[0].abs()).max(1.) {
            return true;
        }
        if x > p[0] {
            *crossings += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContourSegment, PaintContour, point, px, size};
    fn rectangle(x: f32, y: f32, w: f32, h: f32) -> PaintContour {
        PaintContour::from_polygon(vec![
            point(px(x), px(y)),
            point(px(x + w), px(y)),
            point(px(x + w), px(y + h)),
            point(px(x), px(y + h)),
        ])
        .unwrap()
    }
    fn clip() -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(0.)), size(px(80.), px(80.)))
    }
    #[test]
    fn true_cubic_membership_matches_opaque_and_transparent_raster_cells() {
        let contour = PaintContour::from_closed_segments(
            point(px(0.), px(20.)),
            vec![
                ContourSegment::CubicTo(
                    point(px(0.), px(0.)),
                    point(px(40.), px(0.)),
                    point(px(40.), px(20.)),
                ),
                ContourSegment::LineTo(point(px(40.), px(40.))),
                ContourSegment::LineTo(point(px(0.), px(40.))),
            ],
        )
        .unwrap();
        let region = contour.hit_region(1., clip()).unwrap();
        assert!(!region.contains(point(px(1.), px(1.))));
        assert!(!region.contains(point(px(20.), px(4.))));
        assert!(region.contains(point(px(20.), px(6.))));
        let mask = super::super::raster(&region.chain).unwrap();
        for y in 0..mask.height as usize {
            for x in 0..mask.width as usize {
                let alpha = mask.alpha[y * mask.width as usize + x];
                let p = point(
                    Pixels(mask.origin.x.0 + x as f32 + 0.5),
                    Pixels(mask.origin.y.0 + y as f32 + 0.5),
                );
                if alpha == 255 {
                    assert!(region.contains(p), "opaque pixel {p:?}");
                }
                if alpha == 0 {
                    assert!(!region.contains(p), "transparent pixel {p:?}");
                }
            }
        }
        assert!(
            !region
                .coverage_intersects(Bounds::new(point(px(0.), px(0.)), size(px(1.), px(1.))))
                .unwrap()
        );
    }
    #[test]
    fn even_odd_hole_refuses_hits_and_semantic_coverage_inside_cutout() {
        let outer = rectangle(0., 0., 40., 40.);
        let hole = rectangle(10., 10., 20., 20.);
        let shape = PaintContour::with_holes(&outer, vec![hole]).unwrap();
        let region = shape.hit_region(2., clip()).unwrap();
        assert!(region.contains(point(px(3.), px(3.))));
        assert!(!region.contains(point(px(20.), px(20.))));
        assert!(
            !region
                .coverage_intersects(Bounds::new(point(px(12.), px(12.)), size(px(15.), px(15.))))
                .unwrap()
        );
        assert!(
            region
                .coverage_intersects(Bounds::new(point(px(2.), px(2.)), size(px(5.), px(5.))))
                .unwrap()
        );
        let changed = shape
            .hit_region(
                2.,
                Bounds::new(point(px(4.), px(4.)), size(px(20.), px(20.))),
            )
            .unwrap();
        assert_ne!(region, changed);
        assert!(!changed.contains(point(px(3.), px(3.))));
    }
    #[test]
    fn native_chain_snapshot_keeps_all_ancestors_actual_scale_clip_cubics_and_holes() {
        let outer = rectangle(0., 0., 80., 80.);
        let inner = PaintContour::from_closed_segments(
            point(px(0.), px(20.)),
            vec![
                ContourSegment::CubicTo(
                    point(px(0.), px(0.)),
                    point(px(40.), px(0.)),
                    point(px(40.), px(20.)),
                ),
                ContourSegment::LineTo(point(px(40.), px(40.))),
                ContourSegment::LineTo(point(px(0.), px(40.))),
            ],
        )
        .unwrap();
        let compound =
            PaintContour::with_holes(&inner, vec![rectangle(10., 10., 10., 10.)]).unwrap();
        let scale = 1.5;
        let captured = ContourHitRegion {
            chain: Arc::new(ClipChain {
                contours: vec![
                    outer.scaled(scale).unwrap(),
                    compound.scaled(scale).unwrap(),
                ]
                .into(),
                clip: clip().scale(scale),
                effect: None,
            }),
            scale,
            worker: None,
            local_cache: Default::default(),
        };
        let snapshot = captured.geometry_snapshot();
        assert_eq!(snapshot.scale_factor, scale);
        assert_eq!(snapshot.clip_bounds, captured.chain.clip);
        assert_eq!(snapshot.contours.len(), 2);
        assert_eq!(snapshot.contours[0].start, outer.points()[0].scale(scale));
        assert_eq!(
            snapshot.contours[1].segments[0],
            ContourGeometrySegment::CubicTo(
                point(px(0.), px(0.)).scale(scale),
                point(px(40.), px(0.)).scale(scale),
                point(px(40.), px(20.)).scale(scale)
            )
        );
        assert_eq!(snapshot.contours[1].holes.len(), 1);
        assert_eq!(
            snapshot.contours[1].holes[0].start,
            point(px(10.), px(10.)).scale(scale)
        );
        // Retained snapshots have no native/controller/cache owner and survive
        // scope exit without acquiring a new scale or dropping an ancestor.
        drop(captured);
        assert_eq!(snapshot.contours.len(), 2);
    }
}
