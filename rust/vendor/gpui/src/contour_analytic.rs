//! Analytic continuous and circular corner outlines. The GPU evaluates the
//! same signed distance per pixel, so these contours need no coverage raster,
//! no background preparation and no cache, and stay exact through resizing.

use crate::{Bounds, Pixels, ScaledPixels};

/// Record marker distinguishing analytic records from packed coverage masks.
pub(crate) const ANALYTIC_TAG: u32 = 0x414E_4C59;
/// Words per analytic term in the mask table data section.
pub(crate) const TERM_WORDS: usize = 8;
pub(crate) const FLAG_CONTINUOUS: u32 = 1;
pub(crate) const FLAG_COMPRESS: u32 = 2;
pub(crate) const FLAG_HOLE: u32 = 4;
pub(crate) const FLAG_EFFECT: u32 = 8;
pub(crate) const FLAG_SHADOW_TARGET: u32 = 16;

/// SwiftUI's continuous corner for a unit radius, three cubics from the
/// vertical edge to the horizontal edge (extracted on macOS 27.2).
pub(crate) const UNIT_CORNER: [[[f32; 2]; 4]; 3] = [
    [
        [0., 1.528_665],
        [0., 1.088_490],
        [0., 0.868_407],
        [0.074_911_4, 0.631_494],
    ],
    [
        [0.074_911_4, 0.631_494],
        [0.169_060, 0.372_824],
        [0.372_824, 0.169_060],
        [0.631_494, 0.074_911_4],
    ],
    [
        [0.631_494, 0.074_911_4],
        [0.868_407, 0.],
        [1.088_490, 0.],
        [1.528_665, 0.],
    ],
];
/// Samples per cubic in both the CPU reference and every GPU shader.
pub(crate) const SAMPLES_PER_CUBIC: usize = 8;

/// An outline described by a reference rectangle with continuous (SwiftUI
/// `.continuous`) or circular corners, eroded inward by `level`. A stacked
/// sheet is its shell's continuous crown at level `rim`; a hairline is the
/// band between two levels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnalyticOutline {
    /// Rectangle whose corners carry `radius`.
    pub reference: Bounds<Pixels>,
    /// Corner radius of the reference outline.
    pub radius: Pixels,
    /// Inward normal offset of the painted outline from the reference.
    pub level: Pixels,
    /// SwiftUI continuous corners; false selects circular corners.
    pub continuous: bool,
    /// Compress continuous corners along short axes as SwiftUI does for a
    /// `RoundedRectangle`. Eroded sheets keep their uncompressed source corner.
    pub compress: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScaledAnalytic {
    pub origin: [f32; 2],
    pub size: [f32; 2],
    pub radius: f32,
    pub level: f32,
    pub flags: u32,
}

impl AnalyticOutline {
    pub(crate) fn valid(&self) -> bool {
        let r = &self.reference;
        [
            r.origin.x.0,
            r.origin.y.0,
            r.size.width.0,
            r.size.height.0,
            self.radius.0,
            self.level.0,
        ]
        .iter()
        .all(|v| v.is_finite())
            && r.size.width.0 > 0.
            && r.size.height.0 > 0.
            && self.radius.0 >= 0.
    }
    pub(crate) fn scaled(&self, scale: f32) -> ScaledAnalytic {
        let reference: Bounds<ScaledPixels> = self.reference.scale(scale);
        ScaledAnalytic {
            origin: [reference.origin.x.0, reference.origin.y.0],
            size: [reference.size.width.0, reference.size.height.0],
            radius: self.radius.0 * scale,
            level: self.level.0 * scale,
            flags: u32::from(self.continuous) * FLAG_CONTINUOUS
                | u32::from(self.compress) * FLAG_COMPRESS,
        }
    }
}

impl ScaledAnalytic {
    pub(crate) fn term(&self, extra: u32) -> [u32; TERM_WORDS] {
        [
            self.origin[0].to_bits(),
            self.origin[1].to_bits(),
            self.size[0].to_bits(),
            self.size[1].to_bits(),
            self.radius.to_bits(),
            self.level.to_bits(),
            self.flags | extra,
            0,
        ]
    }
    /// Signed distance in device pixels, negative inside the painted outline.
    pub(crate) fn sdf(&self, p: [f32; 2]) -> f32 {
        reference_sdf(
            p,
            self.origin,
            self.size,
            self.radius,
            self.flags & FLAG_CONTINUOUS != 0,
            self.flags & FLAG_COMPRESS != 0,
        ) + self.level
    }
}

/// Continuous corner reach and tail controls for one axis, as SwiftUI
/// compresses a corner whose full reach exceeds half the side.
fn axis_tail(half: f32, radius: f32, compress: bool) -> [f32; 3] {
    let full = UNIT_CORNER[0][0][1];
    let reach = if compress {
        full.min(half / radius)
    } else {
        full
    };
    let factor = (reach - 1.) / (full - 1.);
    let a = 0.82 + (UNIT_CORNER[2][1][0] - 0.82) * factor;
    let b = 0.96 + (UNIT_CORNER[2][2][0] - 0.96) * factor;
    [reach * radius, a * radius, b * radius]
}

/// The reference outline's signed distance. Shaders mirror this exactly.
pub(crate) fn reference_sdf(
    p: [f32; 2],
    origin: [f32; 2],
    size: [f32; 2],
    radius: f32,
    continuous: bool,
    compress: bool,
) -> f32 {
    let half = [size[0] / 2., size[1] / 2.];
    let q = [
        (p[0] - origin[0] - half[0]).abs(),
        (p[1] - origin[1] - half[1]).abs(),
    ];
    // Inward distance from the vertical and horizontal edges of this quadrant.
    let d = [half[0] - q[0], half[1] - q[1]];
    let rect = if d[0] > 0. && d[1] > 0. {
        -d[0].min(d[1])
    } else {
        (-d[0]).max(0.).hypot((-d[1]).max(0.))
    };
    let radius = radius.min(half[0]).min(half[1]);
    if radius <= 0. {
        return rect;
    }
    if !continuous {
        let c = [radius - d[0], radius - d[1]];
        return c[0].max(0.).hypot(c[1].max(0.)) + c[0].max(c[1]).min(0.) - radius;
    }
    let x = axis_tail(half[0], radius, compress);
    let y = axis_tail(half[1], radius, compress);
    if d[0] >= x[0] || d[1] >= y[0] {
        return rect;
    }
    let mut curves = UNIT_CORNER.map(|c| c.map(|v| [v[0] * radius, v[1] * radius]));
    curves[0][0][1] = y[0];
    curves[0][1][1] = y[2];
    curves[0][2][1] = y[1];
    curves[2][1][0] = x[1];
    curves[2][2][0] = x[2];
    curves[2][3][0] = x[0];
    let mut nearest = f32::INFINITY;
    let mut inside = false;
    let mut edge = |a: [f32; 2], b: [f32; 2], curve: bool| {
        if curve {
            let ab = [b[0] - a[0], b[1] - a[1]];
            let ap = [d[0] - a[0], d[1] - a[1]];
            let t = ((ap[0] * ab[0] + ap[1] * ab[1]) / (ab[0] * ab[0] + ab[1] * ab[1]).max(1e-12))
                .clamp(0., 1.);
            nearest = nearest.min((ap[0] - ab[0] * t).hypot(ap[1] - ab[1] * t));
        }
        if (a[1] > d[1]) != (b[1] > d[1])
            && d[0] < (b[0] - a[0]) * (d[1] - a[1]) / (b[1] - a[1]) + a[0]
        {
            inside = !inside;
        }
    };
    // The cutoff region between the corner and the curve is outside the shape.
    edge([0., 0.], [0., y[0]], false);
    let mut previous = [0., y[0]];
    for c in curves {
        for step in 1..=SAMPLES_PER_CUBIC {
            let t = step as f32 / SAMPLES_PER_CUBIC as f32;
            let u = 1. - t;
            let (w0, w1, w2, w3) = (u * u * u, 3. * u * u * t, 3. * u * t * t, t * t * t);
            let next = [
                w0 * c[0][0] + w1 * c[1][0] + w2 * c[2][0] + w3 * c[3][0],
                w0 * c[0][1] + w1 * c[1][1] + w2 * c[2][1] + w3 * c[3][1],
            ];
            edge(previous, next, true);
            previous = next;
        }
    }
    edge(previous, [0., 0.], false);
    rect.max(if inside || d[0] <= 0. || d[1] <= 0. {
        nearest
    } else {
        -nearest
    })
}

fn erf(x: f32) -> f32 {
    let a = x.abs();
    let r = 1. + (0.278_393 + (0.230_389 + (0.000_972 + 0.078_108 * a) * a) * a) * a;
    let r2 = r * r;
    x.signum() * (1. - 1. / (r2 * r2))
}

/// Coverage of analytic terms at a device pixel center; mirrors the shaders.
pub(crate) fn coverage(terms: &[[u32; TERM_WORDS]], p: [f32; 2]) -> f32 {
    let mut total = 1.;
    let mut fill = 1.;
    for term in terms {
        let flags = term[6];
        if flags & FLAG_EFFECT != 0 {
            let sigma = f32::from_bits(term[0]);
            let offset = [f32::from_bits(term[1]), f32::from_bits(term[2])];
            let shifted = [p[0] - offset[0], p[1] - offset[1]];
            let mut blurred = 0.;
            for target in terms.iter().filter(|t| t[6] & FLAG_SHADOW_TARGET != 0) {
                let shape = decode(target);
                let s = shape.sdf(shifted);
                let c = if sigma > 0. {
                    0.5 - 0.5 * erf(s / (sigma * std::f32::consts::SQRT_2))
                } else {
                    (0.5 - s).clamp(0., 1.)
                };
                blurred += if target[6] & FLAG_HOLE != 0 { -c } else { c };
            }
            total *= (1. - blurred.clamp(0., 1.)).clamp(0., 1.);
            continue;
        }
        let c = (0.5 - decode(term).sdf(p)).clamp(0., 1.);
        if flags & FLAG_HOLE != 0 {
            fill *= 1. - c;
        } else {
            total *= fill;
            fill = c;
        }
    }
    total * fill
}

fn decode(term: &[u32; TERM_WORDS]) -> ScaledAnalytic {
    ScaledAnalytic {
        origin: [f32::from_bits(term[0]), f32::from_bits(term[1])],
        size: [f32::from_bits(term[2]), f32::from_bits(term[3])],
        radius: f32::from_bits(term[4]),
        level: f32::from_bits(term[5]),
        flags: term[6] & (FLAG_CONTINUOUS | FLAG_COMPRESS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, px, size};

    fn crown(w: f32, h: f32, r: f32, level: f32, compress: bool) -> ScaledAnalytic {
        AnalyticOutline {
            reference: Bounds::new(point(px(0.), px(0.)), size(px(w), px(h))),
            radius: px(r),
            level: px(level),
            continuous: true,
            compress,
        }
        .scaled(1.)
    }

    #[test]
    fn continuous_corner_meets_edges_and_source_samples() {
        let shape = crown(400., 300., 26., 0., true);
        // Straight edges are exact.
        assert!((shape.sdf([200., 0.]) - 0.).abs() < 1e-4);
        assert!((shape.sdf([200., 10.]) + 10.).abs() < 1e-4);
        assert!((shape.sdf([200., -3.]) - 3.).abs() < 1e-4);
        // The cubic midpoint of the source arc lies on the outline.
        let mid = 0.125 * (0.074_911_4 + 3. * 0.169_060 + 3. * 0.372_824 + 0.631_494) * 26.;
        assert!(shape.sdf([mid, mid]).abs() < 0.05);
        // The source tail stays above the edge until its 39.745 point reach.
        assert!(shape.sdf([21.0, 0.5]) > 0.);
        assert!(shape.sdf([26.0, 0.5]) < 0.);
        assert!(shape.sdf([38.0, 0.0005]) > 0.);
        assert!(shape.sdf([41.0, 0.0005]) < 0.);
        // Symmetric in all quadrants.
        for (a, b) in [([5., 9.], [395., 9.]), ([5., 9.], [5., 291.]), ([5., 9.], [395., 291.])] {
            assert!((shape.sdf(a) - shape.sdf(b)).abs() < 1e-4);
        }
    }

    #[test]
    fn erosion_level_matches_offset_distance() {
        let shell = crown(400., 300., 34., 0., false);
        let sheet = crown(400., 300., 34., 8., false);
        for p in [[3., 3.], [10., 14.], [20., 20.], [200., 8.], [8., 150.]] {
            assert!((sheet.sdf(p) - (shell.sdf(p) + 8.)).abs() < 1e-4);
        }
        // Erosion of the diagonal corner point lies 8 points inward along the normal.
        let edge = 0.125 * (0.074_911_4 + 3. * 0.169_060 + 3. * 0.372_824 + 0.631_494) * 34.;
        let inward = edge + 8. / std::f32::consts::SQRT_2;
        assert!(sheet.sdf([inward, inward]).abs() < 0.1);
    }

    #[test]
    fn compact_bar_compresses_short_axis() {
        let compressed = crown(400., 64., 26., 0., true);
        let full = crown(400., 64., 26., 0., false);
        // The compressed corner meets the side at mid-height; the full one does not.
        assert!(compressed.sdf([0., 32.]).abs() < 1e-4);
        assert!(full.sdf([0., 32.]) > 0.02);
    }

    #[test]
    fn circular_mode_matches_rounded_rectangle() {
        let shape = AnalyticOutline {
            reference: Bounds::new(point(px(0.), px(0.)), size(px(100.), px(100.))),
            radius: px(10.),
            level: px(0.),
            continuous: false,
            compress: false,
        }
        .scaled(2.);
        let center = 20. - 20. / std::f32::consts::SQRT_2;
        assert!(shape.sdf([center, center]).abs() < 1e-3);
    }

    #[test]
    fn band_and_hole_coverage() {
        let outer = crown(100., 100., 10., 0., true);
        let inner = crown(100., 100., 10., 1., true);
        let terms = [outer.term(0), inner.term(FLAG_HOLE)];
        assert_eq!(coverage(&terms, [50., 0.5]), 1.);
        assert_eq!(coverage(&terms, [50., 50.]), 0.);
        assert_eq!(coverage(&terms, [50., -2.]), 0.);
    }

    #[test]
    fn continuous_corner_outer_box_never_bleeds_stroke_or_fill() {
        let pill = crown(400., 64., 26., 0., true);
        // Pixels outside the rounded corner near the bounding-box edges must stay far outside.
        assert!(pill.sdf([2., -0.2]) > 5., "sdf([2, -0.2]) = {}", pill.sdf([2., -0.2]));
        assert!(pill.sdf([-0.2, 2.]) > 5., "sdf([-0.2, 2]) = {}", pill.sdf([-0.2, 2.]));
        assert!(pill.sdf([0., 0.]) > 5., "sdf([0, 0]) = {}", pill.sdf([0., 0.]));
        let outer = crown(400., 64., 26., -0.5, true);
        let inner = crown(400., 64., 26., 0.5, true);
        let band = [outer.term(0), inner.term(FLAG_HOLE)];
        assert_eq!(coverage(&band, [2., -0.2]), 0.);
        assert_eq!(coverage(&band, [-0.2, 2.]), 0.);
        assert_eq!(coverage(&band, [0., 0.]), 0.);
    }
}
