//! Checked native minimum-size conversions. Native execution is separate.
use crate::{Pixels, Size};
use anyhow::{Result, ensure};

pub(crate) fn validate(size: Size<Pixels>) -> Result<()> {
    ensure!(
        [size.width.0, size.height.0]
            .iter()
            .all(|value| value.is_finite() && *value > 0.),
        "minimum frame dimensions must be finite and positive"
    );
    Ok(())
}

/// Minimums round upward: rounding to nearest can admit a smaller native frame.
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    feature = "test-support",
    test
))]
pub(super) fn device_minimum(size: Size<Pixels>, scale: f32) -> Result<[i32; 2]> {
    validate(size)?;
    ensure!(
        scale.is_finite() && scale > 0.,
        "invalid minimum-size scale"
    );
    let values =
        [size.width.0, size.height.0].map(|value| (f64::from(value) * f64::from(scale)).ceil());
    ensure!(
        values
            .iter()
            .all(|value| *value >= 1. && *value <= f64::from(i32::MAX)),
        "minimum frame cannot be represented in native coordinates"
    );
    Ok(values.map(|value| value as i32))
}

#[cfg(any(target_os = "windows", feature = "test-support", test))]
pub(super) fn windows_tracking(
    frame: Option<Size<Pixels>>,
    content: Option<Size<Pixels>>,
    scale: f32,
    border: [i32; 2],
) -> Result<Option<[i32; 2]>> {
    if let Some(frame) = frame {
        return device_minimum(frame, scale).map(Some);
    }
    let Some(content) = content else {
        return Ok(None);
    };
    ensure!(
        border.iter().all(|value| *value >= 0),
        "invalid native frame border"
    );
    let content = device_minimum(content, scale)?;
    let width = content[0].checked_add(border[0]);
    let height = content[1].checked_add(border[1]);
    match (width, height) {
        (Some(width), Some(height)) => Ok(Some([width, height])),
        _ => anyhow::bail!("native content minimum plus border overflows"),
    }
}

#[cfg(any(
    all(any(target_os = "linux", target_os = "freebsd"), feature = "x11"),
    test
))]
pub(super) fn client_from_frame(
    frame: Size<Pixels>,
    scale: f32,
    extents: [u32; 4],
) -> Result<[i32; 2]> {
    let frame = device_minimum(frame, scale)?;
    let horizontal = extents[0].checked_add(extents[1]);
    let vertical = extents[2].checked_add(extents[3]);
    let (Some(horizontal), Some(vertical)) = (horizontal, vertical) else {
        anyhow::bail!("native frame extents overflow");
    };
    let width = i64::from(frame[0]) - i64::from(horizontal);
    let height = i64::from(frame[1]) - i64::from(vertical);
    ensure!(
        width > 0 && height > 0,
        "minimum frame is smaller than native borders"
    );
    Ok([width as i32, height as i32])
}

#[cfg(any(
    all(any(target_os = "linux", target_os = "freebsd"), feature = "x11"),
    test
))]
pub(super) fn frame_from_client(
    client: [i32; 2],
    scale: f32,
    extents: [u32; 4],
) -> Result<Size<Pixels>> {
    ensure!(
        scale.is_finite() && scale > 0.,
        "invalid minimum-size scale"
    );
    ensure!(
        client.iter().all(|value| *value > 0),
        "invalid native client minimum"
    );
    let width = i64::from(client[0]) + i64::from(extents[0]) + i64::from(extents[1]);
    let height = i64::from(client[1]) + i64::from(extents[2]) + i64::from(extents[3]);
    ensure!(
        width <= i64::from(i32::MAX) && height <= i64::from(i32::MAX),
        "native frame minimum overflows"
    );
    let frame = crate::size(
        crate::px(width as f32 / scale),
        crate::px(height as f32 / scale),
    );
    validate(frame)?;
    Ok(frame)
}

#[cfg(any(
    all(any(target_os = "linux", target_os = "freebsd"), feature = "wayland"),
    test
))]
pub(super) fn wayland_geometry(
    frame: Size<Pixels>,
    inset: Pixels,
    tiling: crate::Tiling,
) -> Result<[i32; 2]> {
    validate(frame)?;
    ensure!(
        inset.0.is_finite() && inset.0 >= 0.,
        "invalid client decoration inset"
    );
    let width =
        frame.width.0 - inset.0 * ((u8::from(!tiling.left) + u8::from(!tiling.right)) as f32);
    let height =
        frame.height.0 - inset.0 * ((u8::from(!tiling.top) + u8::from(!tiling.bottom)) as f32);
    device_minimum(crate::size(crate::px(width), crate::px(height)), 1.)
}

/// Preserve every ICCCM field and raw flag; only minimum words may change.
#[cfg(any(
    all(any(target_os = "linux", target_os = "freebsd"), feature = "x11"),
    test
))]
pub(super) fn patch_icccm(mut words: Vec<u32>, minimum: [i32; 2]) -> Result<Vec<u32>> {
    ensure!(
        minimum.iter().all(|value| *value > 0),
        "invalid ICCCM client minimum"
    );
    if words.is_empty() {
        words.resize(18, 0);
    }
    ensure!(
        (15..=18).contains(&words.len()),
        "invalid or oversized ICCCM size hints"
    );
    if words[0] & (1 << 5) != 0 {
        ensure!(
            words[7] as i32 >= minimum[0] && words[8] as i32 >= minimum[1],
            "minimum conflicts with current ICCCM maximum"
        );
    }
    words[0] |= 1 << 4;
    words[5] = minimum[0] as u32;
    words[6] = minimum[1] as u32;
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{px, size};

    #[test]
    fn minimums_refuse_nonfinite_nonpositive_and_native_overflow() {
        for value in [0., -1., f32::NAN, f32::INFINITY] {
            assert!(device_minimum(size(px(value), px(104.)), 1.).is_err());
            assert!(device_minimum(size(px(440.), px(value)), 1.).is_err());
        }
        for scale in [0., -1., f32::NAN, f32::INFINITY] {
            assert!(device_minimum(size(px(440.), px(104.)), scale).is_err());
        }
        assert!(device_minimum(size(px(f32::MAX), px(104.)), 2.).is_err());
        assert!(windows_tracking(None, Some(size(px(440.), px(104.))), 1., [i32::MAX, 0]).is_err());
    }

    #[test]
    fn fractional_dpi_rounds_up_and_outer_minimum_does_not_add_content_border() {
        let minimum = size(px(440.1), px(104.1));
        assert_eq!(device_minimum(minimum, 1.25).unwrap(), [551, 131]);
        assert_eq!(
            windows_tracking(
                Some(minimum),
                Some(size(px(999.), px(999.))),
                1.25,
                [16, 39]
            )
            .unwrap(),
            Some([551, 131])
        );
        assert_eq!(
            windows_tracking(None, Some(minimum), 1.25, [16, 39]).unwrap(),
            Some([567, 170])
        );
        assert_eq!(windows_tracking(None, None, 1., [0, 0]).unwrap(), None);
    }

    #[test]
    fn frame_conversion_keeps_real_borders_and_refuses_underflow() {
        let frame = size(px(440.1), px(104.1));
        let extents = [4, 6, 24, 8];
        let client = client_from_frame(frame, 1.25, extents).unwrap();
        assert_eq!(client, [541, 99]);
        let observed = frame_from_client(client, 1.25, extents).unwrap();
        assert!(observed.width >= frame.width && observed.height >= frame.height);
        assert!(client_from_frame(size(px(4.), px(4.)), 1., extents).is_err());
        assert!(client_from_frame(frame, 1., [u32::MAX, 1, 0, 0]).is_err());
        assert!(frame_from_client([1, 1], 1., [u32::MAX, 0, 0, 0]).is_err());
    }

    #[test]
    fn wayland_geometry_uses_each_actual_untiled_inset_without_framebuffer_scale() {
        let frame = size(px(440.), px(312.));
        assert_eq!(
            wayland_geometry(frame, px(20.), crate::Tiling::default()).unwrap(),
            [400, 272]
        );
        let tiling = crate::Tiling {
            top: true,
            left: true,
            ..Default::default()
        };
        assert_eq!(
            wayland_geometry(frame, px(20.), tiling).unwrap(),
            [420, 292]
        );
        assert_eq!(
            wayland_geometry(frame, px(20.), crate::Tiling::tiled()).unwrap(),
            [440, 312]
        );
        assert!(
            wayland_geometry(size(px(40.), px(40.)), px(20.), crate::Tiling::default()).is_err()
        );
    }
    #[test]
    fn icccm_minimum_preserves_all_other_words_and_refuses_conflicting_maximum() {
        let mut original: Vec<u32> = (0..18).map(|index| 1000 + index).collect();
        original[0] = 0xffff_ffff;
        original[7] = 1200;
        original[8] = 1000;
        let patched = patch_icccm(original.clone(), [440, 312]).unwrap();
        for index in 0..18 {
            if index == 5 {
                assert_eq!(patched[index], 440);
            } else if index == 6 {
                assert_eq!(patched[index], 312);
            } else {
                assert_eq!(patched[index], original[index]);
            }
        }
        assert!(patch_icccm(original, [1201, 312]).is_err());
        assert!(patch_icccm(vec![0; 19], [440, 312]).is_err());
        assert!(patch_icccm(vec![0; 14], [440, 312]).is_err());
        assert_eq!(patch_icccm(vec![0; 15], [440, 312]).unwrap().len(), 15);
        assert_eq!(patch_icccm(vec![], [440, 312]).unwrap().len(), 18);
    }
}
