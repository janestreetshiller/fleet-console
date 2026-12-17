use crate::{Corners, Rect, Segment, ShapeFamily, ShapeTokens, Treatment};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
}

impl Theme {
    pub const ALL: [Theme; 2] = [Theme::Dark, Theme::Light];
    pub fn as_str(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
        }
    }
    fn palette(self) -> (Rgba, Rgba, Rgba, Rgba) {
        match self {
            Theme::Dark => (
                Rgba(14, 14, 15, 255),
                Rgba(30, 30, 32, 255),
                Rgba(44, 44, 47, 255),
                Rgba(255, 247, 230, 46),
            ),
            Theme::Light => (
                Rgba(222, 222, 226, 255),
                Rgba(250, 250, 250, 255),
                Rgba(236, 236, 239, 255),
                Rgba(0, 0, 0, 22),
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub outline: Vec<Segment>,
    pub fill: Option<Rgba>,
    pub stroke: Option<(Rgba, f32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub width: f64,
    pub height: f64,
    pub layers: Vec<Layer>,
}

impl Scene {
    fn new(width: f64, height: f64) -> Self {
        Self {
            width,
            height,
            layers: Vec::new(),
        }
    }
    fn push(&mut self, outline: Vec<Segment>, fill: Rgba, seam: Option<Rgba>) {
        self.layers.push(Layer {
            outline,
            fill: Some(fill),
            stroke: seam.map(|c| (c, 0.5)),
        });
    }
}

pub fn seat_corners(t: &ShapeTokens, shell: Rect, frame: Rect, interior: f64) -> Corners {
    let reveals = [
        (frame.x - shell.x, frame.y - shell.y),
        (shell.max_x() - frame.max_x(), frame.y - shell.y),
        (shell.max_x() - frame.max_x(), shell.max_y() - frame.max_y()),
        (frame.x - shell.x, shell.max_y() - frame.max_y()),
    ];
    Corners(reveals.map(|(dx, dy): (f64, f64)| {
        let reach = dx.max(dy);
        if dx.min(dy) >= -0.5 && t.crown - reach >= t.floor {
            Treatment::Convex(t.nested(reach))
        } else {
            Treatment::Convex(interior)
        }
    }))
}

pub fn bar_scene(family: ShapeFamily, theme: Theme) -> Scene {
    let t = family.tokens();
    let outline = |rect, corners: Corners, continuous| {
        let corners = Corners(corners.0.map(|corner| match corner {
            Treatment::Convex(radius) if family == ShapeFamily::Angular => Treatment::Bevel(radius),
            other => other,
        }));
        crate::outline(rect, corners, continuous)
    };
    let (backer, sheet, seat, seam) = theme.palette();
    let mut scene = Scene::new(400.0, 64.0);
    let shell = Rect::new(0.0, 0.0, scene.width, scene.height);
    scene.push(
        outline(shell, Corners::uniform(t.crown), t.continuous),
        backer,
        Some(seam),
    );
    let field = shell.inset(t.rim);
    scene.push(
        outline(field, Corners::uniform(t.sheet()), t.continuous),
        sheet,
        Some(seam),
    );
    let glyph = Rect::new(
        field.max_x() - 40.0,
        field.y + 4.0,
        36.0,
        field.height - 8.0,
    );
    scene.push(
        outline(glyph, seat_corners(&t, shell, glyph, t.chip), t.continuous),
        seat,
        None,
    );
    scene
}

pub fn workspace_scene(family: ShapeFamily, theme: Theme) -> Scene {
    const SEAT: f64 = 54.0;
    const GAP: f64 = 4.0;
    let t = family.tokens();
    let outline = |rect, corners: Corners, continuous| {
        let corners = Corners(corners.0.map(|corner| match corner {
            Treatment::Convex(radius) if family == ShapeFamily::Angular => Treatment::Bevel(radius),
            other => other,
        }));
        crate::outline(rect, corners, continuous)
    };
    let (backer, sheet, seat, seam) = theme.palette();
    let mut scene = Scene::new(860.0, 560.0);
    let shell = Rect::new(0.0, 0.0, scene.width, scene.height);
    let c = t.continuous;
    scene.push(
        outline(shell, Corners::uniform(t.crown), c),
        backer,
        Some(seam),
    );

    let rail_width = 2.0 * SEAT + GAP + 2.0 * t.rim;
    for index in 0..4 {
        let (col, row) = ((index % 2) as f64, (index / 2) as f64);
        let frame = Rect::new(
            t.rim + col * (SEAT + GAP),
            t.rim + row * (SEAT + GAP),
            SEAT,
            SEAT,
        );
        scene.push(
            outline(frame, seat_corners(&t, shell, frame, t.rail_seat), c),
            seat,
            None,
        );
    }
    let account = Rect::new(t.rim, shell.max_y() - t.rim - SEAT, 2.0 * SEAT + GAP, SEAT);
    scene.push(
        outline(account, seat_corners(&t, shell, account, t.rail_seat), c),
        seat,
        None,
    );

    let content = Rect::new(
        rail_width,
        t.rim,
        shell.width - rail_width - t.rim,
        shell.height - 2.0 * t.rim,
    );
    scene.push(
        outline(content, seat_corners(&t, shell, content, t.floor), c),
        sheet,
        Some(seam),
    );

    let inset = 20.0;
    let mut y = content.y + inset;
    for _ in 0..5 {
        let row = Rect::new(content.x + inset, y, content.width - 2.0 * inset, 52.0);
        scene.push(outline(row, Corners::uniform(t.card), c), seat, None);
        y += 52.0 + 8.0;
    }
    let composer = Rect::new(
        content.x + 12.0,
        content.max_y() - 12.0 - 44.0,
        content.width - 24.0,
        44.0,
    );
    let composer_corners =
        Corners(
            seat_corners(&t, shell, composer, t.floor)
                .0
                .map(|corner| match corner {
                    Treatment::Convex(r) => {
                        Treatment::Convex(r.min(t.nested_in(t.sheet(), 12.0).max(t.floor)))
                    }
                    other => other,
                }),
        );
    scene.push(outline(composer, composer_corners, c), seat, Some(seam));
    scene
}

fn path(segments: &[Segment]) -> Option<tiny_skia::Path> {
    let mut builder = PathBuilder::new();
    for segment in segments {
        match *segment {
            Segment::Move { to } => builder.move_to(to.x as f32, to.y as f32),
            Segment::Line { to } => builder.line_to(to.x as f32, to.y as f32),
            Segment::Cubic { c1, c2, to } => builder.cubic_to(
                c1.x as f32,
                c1.y as f32,
                c2.x as f32,
                c2.y as f32,
                to.x as f32,
                to.y as f32,
            ),
            Segment::Close => builder.close(),
        }
    }
    builder.finish()
}

fn paint(color: Rgba) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.0, color.1, color.2, color.3);
    paint.anti_alias = true;
    paint
}

pub fn rasterize(scene: &Scene, scale: f32) -> Option<Pixmap> {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let mut pixmap = Pixmap::new(
        (scene.width as f32 * scale).ceil() as u32,
        (scene.height as f32 * scale).ceil() as u32,
    )?;
    let transform = Transform::from_scale(scale, scale);
    for layer in &scene.layers {
        let Some(path) = path(&layer.outline) else {
            continue;
        };
        if let Some(fill) = layer.fill {
            pixmap.fill_path(&path, &paint(fill), FillRule::Winding, transform, None);
        }
        if let Some((color, width)) = layer.stroke {
            let stroke = Stroke {
                width,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint(color), &stroke, transform, None);
        }
    }
    Some(pixmap)
}

pub fn png(scene: &Scene, scale: f32) -> Option<Vec<u8>> {
    rasterize(scene, scale)?.encode_png().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(pixmap: &Pixmap, x: u32, y: u32) -> u8 {
        pixmap.pixel(x, y).unwrap().alpha()
    }

    #[test]
    fn families_differ_only_at_the_corners() {
        let rounded = rasterize(&bar_scene(ShapeFamily::Rounded, Theme::Dark), 1.0).unwrap();
        let squared = rasterize(&bar_scene(ShapeFamily::Squared, Theme::Dark), 1.0).unwrap();
        assert_eq!((rounded.width(), rounded.height()), (400, 64));
        assert_eq!(alpha(&rounded, 2, 2), 0);
        assert_eq!(alpha(&squared, 2, 2), 255);
        assert_eq!(rounded.pixel(200, 32), squared.pixel(200, 32));
    }

    #[test]
    fn angular_pixels_cut_straight_corners_and_keep_the_center() {
        let angular=rasterize(&bar_scene(ShapeFamily::Angular,Theme::Dark),1.).unwrap();
        let squared=rasterize(&bar_scene(ShapeFamily::Squared,Theme::Dark),1.).unwrap();
        assert_eq!(alpha(&angular,2,2),0);
        assert_eq!(alpha(&squared,2,2),255);
        assert_eq!(angular.pixel(200,32),squared.pixel(200,32));
    }

    #[test]
    fn rail_seat_in_the_shell_corner_nests_against_the_crown() {
        let t = ShapeFamily::Rounded.tokens();
        let shell = Rect::new(0.0, 0.0, 860.0, 560.0);
        let corners = seat_corners(&t, shell, Rect::new(8.0, 8.0, 54.0, 54.0), t.rail_seat);
        assert_eq!(corners.0[0], Treatment::Convex(18.0));
        assert_eq!(corners.0[1], Treatment::Convex(10.0));
        let squared = ShapeFamily::Squared.tokens();
        let corners = seat_corners(
            &squared,
            shell,
            Rect::new(8.0, 8.0, 54.0, 54.0),
            squared.rail_seat,
        );
        assert_eq!(corners.0, [Treatment::Convex(0.0); 4]);
    }

    #[test]
    fn workspace_renders_at_retina_scale() {
        for family in ShapeFamily::ALL {
            for theme in Theme::ALL {
                let bytes = png(&workspace_scene(family, theme), 2.0).unwrap();
                assert_eq!(&bytes[1..4], b"PNG");
            }
        }
    }
}
