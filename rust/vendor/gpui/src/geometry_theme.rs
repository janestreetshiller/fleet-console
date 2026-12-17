use crate::{Bounds, Corners, Global, PaintContour, Pixels, point, px};

/// Application-wide geometry family for styled controls and surfaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GeometryMode {
    /// Straight chamfered corners.
    Angular,
    /// Exact square corners.
    Squared,
    /// Continuous rounded corners.
    #[default]
    Rounded,
}
impl GeometryMode {
    /// Geometry choices, in their Settings and command-palette order.
    pub const ALL: [Self; 3] = [Self::Angular, Self::Squared, Self::Rounded];
}

/// Geometry tokens installed in the application theme context.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeometryTokens {
    /// Active geometry mode.
    pub mode: GeometryMode,
    /// Maximum chamfer in logical pixels.
    pub chamfer: f32,
    /// Physical pixels in the standard hairline.
    pub border_pixels: f32,
    /// Standard logical spacing.
    pub spacing: f32,
}
impl Default for GeometryTokens {
    fn default() -> Self {
        Self {
            mode: GeometryMode::Rounded,
            chamfer: 8.,
            border_pixels: 1.,
            spacing: 8.,
        }
    }
}
impl Global for GeometryTokens {}
impl GeometryTokens {
    fn shape_family(self) -> ouros_shape::ShapeFamily {
        match self.mode {
            GeometryMode::Angular => ouros_shape::ShapeFamily::Angular,
            GeometryMode::Squared => ouros_shape::ShapeFamily::Squared,
            GeometryMode::Rounded => ouros_shape::ShapeFamily::Rounded,
        }
    }

    /// Resolve an authored corner through the selected geometry family.
    pub fn radius(self, authored: Pixels) -> Pixels {
        px(self.shape_family().radius(f64::from(authored.0)) as f32)
    }

    /// Resolve every authored corner through the application theme.
    pub fn radii(self, radii: Corners<Pixels>) -> Corners<Pixels> {
        radii.map(|radius| self.radius(*radius))
    }

    /// Inset a nested surface: rounded radii subtract padding; chamfers keep
    /// the diagonal parallel at the same distance as the straight edges.
    pub fn nested_radius(self, outer: Pixels, padding: Pixels) -> Pixels {
        px(self.shape_family().tokens().nested_in(
            f64::from(finite_nonnegative(outer.0)),
            f64::from(finite_nonnegative(padding.0)),
        ) as f32)
    }

    /// Resolve a physical hairline at 1x, Retina, or any positive display scale.
    pub fn hairline(self, scale: f32) -> Pixels {
        let pixels = if self.border_pixels.is_finite() && self.border_pixels > 0. {
            self.border_pixels
        } else {
            1.
        };
        px(pixels / valid_scale(scale))
    }

    /// Squared borders use one theme hairline; absent borders stay absent.
    pub fn border_width(self, authored: Pixels, scale: f32) -> Pixels {
        if !authored.0.is_finite() || authored.0 <= 0. {
            return Pixels::ZERO;
        }
        if self.mode == GeometryMode::Squared {
            self.hairline(scale)
        } else {
            authored
        }
    }

    /// Align both sides of a squared border to physical device pixels.
    pub fn align_bounds(self, bounds: Bounds<Pixels>, scale: f32) -> Bounds<Pixels> {
        if self.mode != GeometryMode::Squared {
            return bounds;
        }
        let scale = valid_scale(scale);
        let align = |value: Pixels| px((value.0 * scale).round() / scale);
        Bounds::from_corners(bounds.origin.map(align), bounds.bottom_right().map(align))
    }

    /// Construct a closed eight-vertex chamfer contour, clamped for small controls.
    pub fn contour(
        self,
        bounds: Bounds<Pixels>,
        radii: Corners<Pixels>,
    ) -> crate::Result<PaintContour> {
        let radii = self.radii(radii).clamp_radii_for_quad_size(bounds.size);
        let (x, y) = (bounds.origin.x, bounds.origin.y);
        let (right, bottom) = (bounds.right(), bounds.bottom());
        PaintContour::from_polygon(vec![
            point(x + radii.top_left, y),
            point(right - radii.top_right, y),
            point(right, y + radii.top_right),
            point(right, bottom - radii.bottom_right),
            point(right - radii.bottom_right, bottom),
            point(x + radii.bottom_left, bottom),
            point(x, bottom - radii.bottom_left),
            point(x, y + radii.top_left),
        ])
    }
}
fn finite_nonnegative(value: f32) -> f32 {
    if value.is_finite() { value.max(0.) } else { 0. }
}
fn valid_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0. {
        scale
    } else {
        1.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::size;
    fn tokens(mode: GeometryMode) -> GeometryTokens {
        GeometryTokens {
            mode,
            ..Default::default()
        }
    }

    #[test]
    fn angular_contours_cut_corners_with_straight_edges() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(40.)));
        let contour = tokens(GeometryMode::Angular)
            .contour(bounds, Corners::all(px(26.)))
            .unwrap();
        assert_eq!(
            contour.points(),
            &[
                point(px(8.), px(0.)),
                point(px(92.), px(0.)),
                point(px(100.), px(8.)),
                point(px(100.), px(32.)),
                point(px(92.), px(40.)),
                point(px(8.), px(40.)),
                point(px(0.), px(32.)),
                point(px(0.), px(8.)),
            ]
        );
        assert_eq!(contour.bounds(), bounds);
    }
    #[test]
    fn square_radii_are_zero_and_all_visible_borders_are_physical_hairlines() {
        let tokens = tokens(GeometryMode::Squared);
        assert_eq!(
            tokens.radii(Corners::all(px(26.))),
            Corners::all(Pixels::ZERO)
        );
        for scale in [1., 2., 3.] {
            for width in [0.5, 1., 2., 8.] {
                assert_eq!(tokens.border_width(px(width), scale).0 * scale, 1.);
            }
            assert_eq!(tokens.border_width(Pixels::ZERO, scale), Pixels::ZERO);
            let bounds = tokens.align_bounds(
                Bounds::new(point(px(0.23), px(1.17)), size(px(71.42), px(24.19))),
                scale,
            );
            for coordinate in [
                bounds.origin.x,
                bounds.origin.y,
                bounds.right(),
                bounds.bottom(),
            ] {
                assert!((coordinate.0 * scale - (coordinate.0 * scale).round()).abs() < 0.0001);
            }
        }
    }
    #[test]
    fn rounded_nested_radii_follow_padding_without_a_minimum_radius_override() {
        let tokens = tokens(GeometryMode::Rounded);
        for (outer, padding) in [(26., 8.), (6., 4.), (3., 3.)] {
            assert_eq!(
                tokens.nested_radius(px(outer), px(padding)).0 + padding,
                outer
            );
        }
        assert_eq!(tokens.nested_radius(px(3.), px(9.)), Pixels::ZERO);
    }
    #[test]
    fn nested_chamfers_keep_diagonal_borders_parallel() {
        let tokens = tokens(GeometryMode::Angular);
        let outer = 8.;
        let padding = 2.;
        let inner = tokens.nested_radius(px(outer), px(padding)).0;
        let diagonal_distance = (2. * padding + inner - outer) / std::f32::consts::SQRT_2;
        assert!((diagonal_distance - padding).abs() < 0.0001);
    }
    #[test]
    fn small_and_asymmetric_chamfers_stay_within_control_bounds() {
        let bounds = Bounds::new(point(px(-7.), px(3.)), size(px(5.), px(3.)));
        let contour = tokens(GeometryMode::Angular)
            .contour(
                bounds,
                Corners {
                    top_left: px(30.),
                    top_right: px(0.),
                    bottom_left: px(2.),
                    bottom_right: px(9.),
                },
            )
            .unwrap();
        for point in contour.points() {
            assert!(point.x >= bounds.origin.x && point.x <= bounds.right());
            assert!(point.y >= bounds.origin.y && point.y <= bounds.bottom());
        }
    }
    #[test]
    fn invalid_tokens_and_authored_values_never_produce_nan_radii_or_hairlines() {
        for mode in GeometryMode::ALL {
            let tokens = GeometryTokens {
                mode,
                chamfer: f32::NAN,
                border_pixels: f32::NAN,
                ..Default::default()
            };
            for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.] {
                assert_eq!(tokens.radius(px(value)), Pixels::ZERO);
                assert_eq!(tokens.border_width(px(value), 2.), Pixels::ZERO);
                assert!(tokens.nested_radius(px(8.), px(value)).0.is_finite());
            }
            for scale in [0., -1., f32::NAN, f32::INFINITY] {
                assert_eq!(tokens.hairline(scale), px(1.));
            }
        }
    }
    #[gpui::test]
    fn geometry_global_switches_immediately_without_recreating_the_app(
        cx: &mut crate::TestAppContext,
    ) {
        cx.update(|cx| {
            for mode in GeometryMode::ALL {
                cx.set_global(tokens(mode));
                assert_eq!(cx.global::<GeometryTokens>().mode, mode);
                assert_eq!(
                    cx.global::<GeometryTokens>().radius(px(12.)),
                    tokens(mode).radius(px(12.))
                );
            }
        });
    }
}
