use crate::{Bounds, Pixels, point, px, size};
use anyhow::{Result, ensure};

fn validate_rect(rect: [f64; 4]) -> Result<()> {
    ensure!(
        rect.iter().all(|value| value.is_finite()) && rect[2] > 0. && rect[3] > 0.,
        "invalid native display rectangle"
    );
    ensure!(
        (rect[0] + rect[2]).is_finite() && (rect[1] + rect[3]).is_finite(),
        "native display rectangle overflow"
    );
    Ok(())
}
fn contained(outer: [f64; 4], inner: [f64; 4]) -> Result<()> {
    validate_rect(outer)?;
    validate_rect(inner)?;
    ensure!(
        inner[0] >= outer[0]
            && inner[1] >= outer[1]
            && inner[0] + inner[2] <= outer[0] + outer[2]
            && inner[1] + inner[3] <= outer[1] + outer[3],
        "native work area escapes display viewport"
    );
    Ok(())
}
fn logical(rect: [f64; 4], scale: f64) -> Result<Bounds<Pixels>> {
    ensure!(
        scale.is_finite() && scale > 0.,
        "invalid native display scale"
    );
    let values = rect.map(|value| (value / scale) as f32);
    ensure!(
        values.iter().all(|value| value.is_finite()) && values[2] > 0. && values[3] > 0.,
        "native work area cannot be represented in logical pixels"
    );
    Ok(Bounds::new(
        point(px(values[0]), px(values[1])),
        size(px(values[2]), px(values[3])),
    ))
}

/// AppKit rectangles use bottom-left desktop coordinates. GPUI's Mac window
/// and display bounds use a top-left origin local to the selected display.
#[cfg(any(target_os = "macos", test))]
pub(super) fn cocoa_work_area(screen: [f64; 4], visible: [f64; 4]) -> Result<Bounds<Pixels>> {
    contained(screen, visible)?;
    logical(
        [
            visible[0] - screen[0],
            screen[1] + screen[3] - visible[1] - visible[3],
            visible[2],
            visible[3],
        ],
        1.,
    )
}

/// Windows and EWMH rectangles already have a top-left origin. Windows keeps
/// the backend's existing per-monitor logical virtual-screen coordinate frame.
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    test
))]
pub(super) fn top_left_work_area(
    screen: [f64; 4],
    work: [f64; 4],
    scale: f64,
) -> Result<Bounds<Pixels>> {
    contained(screen, work)?;
    logical(work, scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    // Coordinate conversion fixtures only; these are not native monitor proof.
    #[test]
    fn cocoa_left_dock_and_menu_bar_use_display_local_top_left() {
        let bounds =
            cocoa_work_area([-1440., 120., 1440., 900.], [-1360., 120., 1360., 875.]).unwrap();
        assert_eq!(
            bounds,
            Bounds::new(point(px(80.), px(25.)), size(px(1360.), px(875.)))
        );
        let bounds =
            cocoa_work_area([900., -1200., 1920., 1200.], [900., -1140., 1920., 1110.]).unwrap();
        assert_eq!(bounds.origin, point(px(0.), px(30.)));
    }
    #[test]
    fn windows_negative_monitor_origin_and_dpi_are_retained() {
        let bounds =
            top_left_work_area([-3840., 0., 3840., 2160.], [-3840., 0., 3760., 2160.], 2.).unwrap();
        assert_eq!(
            bounds,
            Bounds::new(point(px(-1920.), px(0.)), size(px(1880.), px(1080.)))
        );
        let bounds =
            top_left_work_area([0., -1080., 1920., 1080.], [0., -1050., 1920., 1020.], 1.5)
                .unwrap();
        assert_eq!(bounds.origin, point(px(0.), px(-700.)));
    }
    #[test]
    fn malformed_uncontained_or_unrepresentable_work_area_is_refused() {
        for work in [
            [0., 0., 0., 10.],
            [0., 0., 1001., 10.],
            [-1., 0., 20., 20.],
            [0., f64::NAN, 10., 10.],
        ] {
            assert!(top_left_work_area([0., 0., 1000., 800.], work, 1.).is_err());
        }
        for scale in [0., -1., f64::NAN, f64::INFINITY, f64::MIN_POSITIVE] {
            assert!(
                top_left_work_area([0., 0., 1000., 800.], [0., 0., 100., 100.], scale).is_err()
            );
        }
        assert!(cocoa_work_area([0., 0., 10., 10.], [0., 0., 11., 10.]).is_err());
    }
}
