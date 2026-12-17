//! The ObsidianGlass material: the port of `shaders/ObsidianGlass.metal`
//! from the earlier Ouros-X Swift app.
//!
//! The uniform ABI is the contract: 96 bytes, 16-byte aligned, with the
//! offsets the Metal source pins (`base_color` at 16, the rim lights at
//! 32 and 48, `_padding` at 80). The shader math lives here in Rust for
//! CPU tests and in the backend shaders (WGSL/Metal/HLSL) for render.

use std::fmt;

/// The glass uniform block, exactly the Swift shader's `GlassUniforms`.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C, align(16))]
pub struct GlassUniforms {
    /// The rendered surface's logical size in points.
    pub surface_dimensions: [f32; 2],
    /// Corner radius of the squircle mask, clamped in-shader.
    pub corner_radius: f32,
    /// The superellipse exponent; the Swift app always passes 4.2.
    pub squircle_exponent: f32,
    /// The glass base color; its alpha is the backdrop mix factor.
    pub base_color: [f32; 4],
    /// Rim light along the north (top) edge.
    pub rim_light_north: [f32; 4],
    /// Rim light along the south (bottom) edge.
    pub rim_light_south: [f32; 4],
    /// Rim thickness in points.
    pub rim_thickness_pts: f32,
    /// Grain amplitude; centered noise added to the composite.
    pub grain_amplitude: f32,
    /// Backdrop saturation multiplier before the base mix.
    pub saturation_boost: f32,
    /// Backdrop blur downscale factor.
    pub backdrop_blur_downscale: f32,
    /// ABI padding to 96 bytes.
    pub _padding: [f32; 2],
}

impl Default for GlassUniforms {
    fn default() -> Self {
        Self {
            surface_dimensions: [0.0; 2],
            corner_radius: 0.0,
            squircle_exponent: 4.2,
            base_color: [0.0; 4],
            rim_light_north: [0.0; 4],
            rim_light_south: [0.0; 4],
            rim_thickness_pts: 0.0,
            grain_amplitude: 0.0,
            saturation_boost: 1.0,
            backdrop_blur_downscale: 1.0,
            _padding: [0.0; 2],
        }
    }
}

impl GlassUniforms {
    /// The ABI size the Metal source asserts: 96 bytes.
    pub const ABI_SIZE: usize = 96;

    /// The default squircle exponent from the Swift material.
    pub const SQUIRCLE_EXPONENT: f32 = 4.2;

    // The offsets the Metal source pins.
    pub const OFFSET_BASE_COLOR: usize = 16;
    pub const OFFSET_RIM_NORTH: usize = 32;
    pub const OFFSET_RIM_SOUTH: usize = 48;
    pub const OFFSET_PADDING: usize = 80;
}

impl fmt::Display for GlassUniforms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Glass({:?} r={} base={:?})",
            self.surface_dimensions, self.corner_radius, self.base_color
        )
    }
}

/// The Swift shader's squircle signed distance: branchless continuous
/// superellipse at the given exponent. Negative coordinates must be
/// clamped before the fractional power; `r` is clamped to the surface.
pub fn squircle_sdf(p: [f32; 2], dimensions: [f32; 2], r: f32, exponent: f32) -> f32 {
    let r = r.min(dimensions[0].min(dimensions[1]) * 0.5);
    let q = [
        p[0].abs() - (dimensions[0] * 0.5 - r),
        p[1].abs() - (dimensions[1] * 0.5 - r),
    ];
    let outside = [q[0].max(0.0), q[1].max(0.0)];
    let norm = (outside[0].powf(exponent) + outside[1].powf(exponent)).powf(1.0 / exponent);
    let inside = q[0].max(q[1]).min(0.0);
    norm + inside - r
}

/// The Swift shader's hash-based dither noise in [0, 1).
pub fn dither_prng(uv: [f32; 2]) -> f32 {
    let mut p3 = [
        (uv[0] * 0.1031).fract(),
        (uv[1] * 0.1031).fract(),
        (uv[1] * 0.1031).fract(),
    ];
    let dot = p3[0] * p3[1] + p3[1] * p3[2] + p3[2] * p3[0] + 33.33;
    p3[0] += dot;
    p3[1] += p3[1] * p3[2] + 33.33;
    ((p3[0] + p3[1]) * p3[2]).fract()
}

/// Luminance-preserving saturation adjustment, as in the Swift shader.
pub fn adjust_saturation(rgb: [f32; 3], adjustment: f32) -> [f32; 3] {
    let luminance = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
    [
        luminance + (rgb[0] - luminance) * adjustment,
        luminance + (rgb[1] - luminance) * adjustment,
        luminance + (rgb[2] - luminance) * adjustment,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(a: f32, b: f32, what: &str) {
        assert!(
            (a - b).abs() < 1e-4,
            "{what}: {a} vs {b} (delta {})",
            (a - b).abs()
        );
    }

    #[test]
    fn uniform_abi_matches_the_swift_shader_contract() {
        assert_eq!(
            std::mem::size_of::<GlassUniforms>(),
            GlassUniforms::ABI_SIZE,
            "the Metal source pins sizeof(GlassUniforms) == 96"
        );
        assert_eq!(
            std::mem::align_of::<GlassUniforms>(),
            16,
            "the Metal source pins alignof(GlassUniforms) == 16"
        );
        // The pinned offsets, restated from the .metal static_asserts.
        assert_eq!(
            std::mem::offset_of!(GlassUniforms, base_color),
            GlassUniforms::OFFSET_BASE_COLOR
        );
        assert_eq!(
            std::mem::offset_of!(GlassUniforms, rim_light_north),
            GlassUniforms::OFFSET_RIM_NORTH
        );
        assert_eq!(
            std::mem::offset_of!(GlassUniforms, rim_light_south),
            GlassUniforms::OFFSET_RIM_SOUTH
        );
        assert_eq!(
            std::mem::offset_of!(GlassUniforms, _padding),
            GlassUniforms::OFFSET_PADDING
        );
    }

    #[test]
    fn squircle_sdf_matches_the_swift_signed_distance() {
        // Center of the surface: the signed distance is the distance to
        // the nearest edge, half the height minus nothing.
        let d = squircle_sdf([0.0, 0.0], [400.0, 64.0], 14.0, 4.2);
        assert_close(d, -32.0, "sdf at center");
        // At the edge midpoint the distance is zero.
        let d = squircle_sdf([200.0, 0.0], [400.0, 64.0], 14.0, 4.2);
        assert_close(d, 0.0, "sdf at edge midpoint");
        // The radius never exceeds half the smaller side.
        let d = squircle_sdf([0.0, 0.0], [400.0, 64.0], 100.0, 4.2);
        assert_close(d, -32.0, "sdf clamps radius");
    }

    #[test]
    fn saturation_preserves_luminance() {
        let boosted = adjust_saturation([0.5, 0.4, 0.3], 1.4);
        let base = 0.2126 * 0.5 + 0.7152 * 0.4 + 0.0722 * 0.3;
        let after = 0.2126 * boosted[0] + 0.7152 * boosted[1] + 0.0722 * boosted[2];
        assert_close(base, after, "saturation keeps luminance");
    }

    #[test]
    fn prng_is_deterministic_and_in_range() {
        let a = dither_prng([12.5, 3.25]);
        let b = dither_prng([12.5, 3.25]);
        assert_eq!(a, b, "same uv, same grain");
        assert!((0.0..1.0).contains(&a));
        assert_ne!(a, dither_prng([12.5, 3.5]), "different uv, different grain");
    }
}
