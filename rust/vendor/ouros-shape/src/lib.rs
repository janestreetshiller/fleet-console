#[cfg(feature = "render")]
pub mod render;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShapeFamily {
    #[default]
    Rounded,
    Squared,
    Angular,
}

impl ShapeFamily {
    pub const ALL: [ShapeFamily; 3] = [ShapeFamily::Angular, ShapeFamily::Squared, ShapeFamily::Rounded];
    pub const MICRO_RADIUS: f64 = 0.0;
    pub const CHAMFER: f64 = 8.0;

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "rounded" => Some(Self::Rounded),
            "squared" => Some(Self::Squared),
            "angular" => Some(Self::Angular),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rounded => "rounded",
            Self::Squared => "squared",
            Self::Angular => "angular",
        }
    }

    pub fn tokens(self) -> ShapeTokens {
        ShapeTokens::for_family(self)
    }

    pub fn radius(self, rounded: f64) -> f64 {
        let rounded = if rounded.is_finite() {
            rounded.max(0.0)
        } else {
            0.0
        };
        match self {
            Self::Rounded => rounded,
            Self::Squared => 0.0,
            Self::Angular => rounded.min(Self::CHAMFER),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShapeTokens {
    pub family: ShapeFamily,
    pub crown: f64,
    pub rim: f64,
    pub floor: f64,
    pub chip: f64,
    pub card: f64,
    pub pane: f64,
    pub rail_seat: f64,
    pub continuous: bool,
}

impl ShapeTokens {
    pub const RIM: f64 = 8.0;

    pub fn for_family(family: ShapeFamily) -> Self {
        let r = |value| family.radius(value);
        Self {
            family,
            crown: r(26.0),
            rim: Self::RIM,
            floor: r(6.0),
            chip: r(8.0),
            card: r(6.0),
            pane: r(12.0),
            rail_seat: r(10.0),
            continuous: family == ShapeFamily::Rounded,
        }
    }

    pub fn nested(&self, inset: f64) -> f64 {
        self.nested_in(self.crown, inset)
    }

    pub fn nested_in(&self, parent: f64, inset: f64) -> f64 {
        let outer = self.family.radius(parent);
        let inset = if inset.is_finite() { inset.max(0.0) } else { 0.0 };
        let inset = if self.family == ShapeFamily::Angular {
            inset * (2.0 - std::f64::consts::SQRT_2)
        } else { inset };
        (outer - inset).max(0.0)
    }

    pub fn sheet(&self) -> f64 {
        self.nested(self.rim)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    pub fn max_x(&self) -> f64 {
        self.x + self.width
    }
    pub fn max_y(&self) -> f64 {
        self.y + self.height
    }
    pub fn inset(&self, amount: f64) -> Self {
        Self::new(
            self.x + amount,
            self.y + amount,
            (self.width - 2.0 * amount).max(0.0),
            (self.height - 2.0 * amount).max(0.0),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "value")]
pub enum Treatment {
    Convex(f64),
    Concave(f64),
    Cut,
    Bevel(f64),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Corners(pub [Treatment; 4]);

impl Corners {
    pub fn uniform(radius: f64) -> Self {
        Self([Treatment::Convex(radius); 4])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum Segment {
    Move { to: Point },
    Line { to: Point },
    Cubic { c1: Point, c2: Point, to: Point },
    Close,
}

const CONTINUOUS_REACH: f64 = 1.528_664_946_556_091_3;
const CONTINUOUS: [[f64; 2]; 9] = [
    [1.088_490_009_307_861_3, 0.0],
    [0.868_407_011_032_104_5, 0.0],
    [0.631_493_985_652_923_6, 0.074_911_400_675_773_62],
    [0.372_824_013_233_184_8, 0.169_060_006_737_709_05],
    [0.169_060_006_737_709_05, 0.372_824_013_233_184_8],
    [0.074_911_400_675_773_62, 0.631_493_985_652_923_6],
    [0.0, 0.868_407_011_032_104_5],
    [0.0, 1.088_490_009_307_861_3],
    [0.0, CONTINUOUS_REACH],
];
const CIRCLE_K: f64 = 0.552_284_75;

/// The three cubic curves forming one continuous convex corner.
///
/// The curve starts on the vertical edge and ends on the horizontal edge.
/// Keeping this normalized profile here lets renderers build seats and
/// parallel corners without carrying their own radius-specific curve tables.
pub fn continuous_corner(radius: f64) -> Option<[[Point; 4]; 3]> {
    if !radius.is_finite() || radius <= 0.0 {
        return None;
    }
    let scale = radius;
    let mut current = Point::new(radius * CONTINUOUS_REACH, 0.0);
    let mut curves = Vec::with_capacity(3);
    for c in CONTINUOUS.chunks(3) {
        let point = |pair: [f64; 2]| Point::new(pair[0] * scale, pair[1] * scale);
        let c1 = point(c[0]);
        let c2 = point(c[1]);
        let end = point(c[2]);
        curves.push([current, c1, c2, end]);
        current = end;
    }
    curves.reverse();
    let curves: [[Point; 4]; 3] = curves.try_into().ok()?;
    Some(curves.map(|[start, c1, c2, end]| [end, c2, c1, start]))
}

pub fn outline(rect: Rect, corners: Corners, continuous: bool) -> Vec<Segment> {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return Vec::new();
    }
    let half = rect.width.min(rect.height) / 2.0;
    let reach_factor = if continuous { CONTINUOUS_REACH } else { 1.0 };
    let reach = |t: Treatment| match t {
        Treatment::Convex(r) => (r.max(0.0) * reach_factor).min(half),
        Treatment::Concave(f) | Treatment::Bevel(f) => f.max(0.0).min(half),
        Treatment::Cut => 0.0,
    };
    let [tl, tr, br, bl] = corners.0;
    let (x0, y0, x1, y1) = (rect.x, rect.y, rect.max_x(), rect.max_y());
    let mut path = vec![Segment::Move {
        to: Point::new(x0 + reach(tl), y0),
    }];
    let mut corner = |t: Treatment, at: Point, along: Point, across: Point| {
        let station = reach(t);
        let local = |a: f64, b: f64| {
            Point::new(
                at.x + along.x * a + across.x * b,
                at.y + along.y * a + across.y * b,
            )
        };
        path.push(Segment::Line {
            to: local(station, 0.0),
        });
        match t {
            Treatment::Cut => {}
            Treatment::Bevel(_) => path.push(Segment::Line { to: local(0.0, station) }),
            Treatment::Concave(_) => {
                let k = station * CIRCLE_K;
                path.push(Segment::Cubic {
                    c1: local(station, k),
                    c2: local(k, station),
                    to: local(0.0, station),
                });
            }
            Treatment::Convex(_) if continuous => {
                if let Some(curves) = continuous_corner(station / CONTINUOUS_REACH) {
                    for [start, c1, c2, _] in curves.into_iter().rev() {
                        path.push(Segment::Cubic {
                            c1: local(c2.x, c2.y),
                            c2: local(c1.x, c1.y),
                            to: local(start.x, start.y),
                        });
                    }
                }
            }
            Treatment::Convex(_) => {
                let k = station * (1.0 - CIRCLE_K);
                path.push(Segment::Cubic {
                    c1: local(k, 0.0),
                    c2: local(0.0, k),
                    to: local(0.0, station),
                });
            }
        }
    };
    corner(
        tr,
        Point::new(x1, y0),
        Point::new(-1.0, 0.0),
        Point::new(0.0, 1.0),
    );
    corner(
        br,
        Point::new(x1, y1),
        Point::new(0.0, -1.0),
        Point::new(-1.0, 0.0),
    );
    corner(
        bl,
        Point::new(x0, y1),
        Point::new(1.0, 0.0),
        Point::new(0.0, -1.0),
    );
    corner(
        tl,
        Point::new(x0, y0),
        Point::new(0.0, 1.0),
        Point::new(1.0, 0.0),
    );
    path.push(Segment::Close);
    path
}

pub fn rounded_rect(family: ShapeFamily, rect: Rect, radius: f64) -> Vec<Segment> {
    outline(
        rect,
        if family == ShapeFamily::Angular { Corners([Treatment::Bevel(family.radius(radius)); 4]) } else { Corners::uniform(family.radius(radius)) },
        family.tokens().continuous,
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    family: Option<String>,
    #[serde(default)]
    outline: Option<OutlineRequest>,
}

#[derive(Deserialize)]
struct OutlineRequest {
    rect: Rect,
    corners: Corners,
}

pub fn handle(input: &str) -> serde_json::Value {
    let request: Request =
        match serde_json::from_str(if input.trim().is_empty() { "{}" } else { input }) {
            Ok(request) => request,
            Err(_) => return serde_json::json!({"error": "invalidRequest"}),
        };
    let Some(family) = request.family.as_deref() else {
        return serde_json::json!({
            "rounded": ShapeFamily::Rounded.tokens(),
            "squared": ShapeFamily::Squared.tokens(),
            "angular": ShapeFamily::Angular.tokens(),
        });
    };
    let Some(family) = ShapeFamily::parse(family) else {
        return serde_json::json!({"error": "unknownFamily"});
    };
    let mut reply = serde_json::json!({"tokens": family.tokens()});
    if let Some(OutlineRequest { rect, corners }) = request.outline {
        let resolved = Corners(corners.0.map(|t| match t {
            Treatment::Convex(r) if family == ShapeFamily::Angular => Treatment::Bevel(family.radius(r)),
            Treatment::Convex(r) => Treatment::Convex(family.radius(r)),
            Treatment::Concave(f) => Treatment::Concave(family.radius(f)),
            Treatment::Cut => Treatment::Cut,
            Treatment::Bevel(r) => Treatment::Bevel(family.radius(r)),
        }));
        reply["outline"] = serde_json::json!(outline(rect, resolved, family.tokens().continuous));
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_tokens_match_the_shipped_geometry() {
        let t = ShapeFamily::Rounded.tokens();
        assert_eq!(
            (t.crown, t.rim, t.floor, t.chip, t.card, t.pane, t.rail_seat),
            (26.0, 8.0, 6.0, 8.0, 6.0, 12.0, 10.0)
        );
        assert_eq!(t.sheet(), 18.0);
        assert_eq!(t.nested(20.0), 6.0);
        assert_eq!(t.nested(40.0), 0.0);
        assert_eq!(t.nested_in(6.0, 4.0), 2.0);
        assert!(t.continuous);
    }

    #[test]
    fn squared_has_zero_radius_everywhere() {
        let t = ShapeFamily::Squared.tokens();
        for radius in [
            t.crown,
            t.floor,
            t.chip,
            t.card,
            t.pane,
            t.rail_seat,
            t.sheet(),
            t.nested(3.0),
        ] {
            assert_eq!(radius, ShapeFamily::MICRO_RADIUS);
        }
        assert_eq!(t.rim, 8.0);
        assert_eq!(ShapeFamily::Squared.radius(1.0), 0.0);
        assert_eq!(ShapeFamily::Squared.radius(f64::NAN), 0.0);
        assert!(!t.continuous);
    }

    #[test]
    fn angular_is_a_closed_chamfer_without_curves() {
        let path = rounded_rect(ShapeFamily::Angular, Rect::new(0., 0., 100., 40.), 26.);
        assert_eq!(path[0], Segment::Move { to: Point::new(8., 0.) });
        assert!(path.iter().all(|s| !matches!(s, Segment::Cubic { .. })));
        assert!(path.contains(&Segment::Line { to: Point::new(100., 8.) }));
        assert!(matches!(path.last(), Some(Segment::Close)));
        assert_eq!(ShapeFamily::parse("Angular"), Some(ShapeFamily::Angular));
        assert_eq!(serde_json::from_str::<ShapeFamily>("\"angular\"").unwrap(), ShapeFamily::Angular);
    }

    fn bounds(path: &[Segment]) -> (f64, f64, f64, f64) {
        let mut b = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        let mut grow = |p: &Point| {
            b = (b.0.min(p.x), b.1.min(p.y), b.2.max(p.x), b.3.max(p.y));
        };
        for s in path {
            match s {
                Segment::Move { to } | Segment::Line { to } => grow(to),
                Segment::Cubic { c1, c2, to } => {
                    grow(c1);
                    grow(c2);
                    grow(to)
                }
                Segment::Close => {}
            }
        }
        b
    }

    #[test]
    fn outlines_stay_inside_their_rect_and_close() {
        let rect = Rect::new(10.0, 20.0, 400.0, 64.0);
        for family in ShapeFamily::ALL {
            let path = rounded_rect(family, rect, 26.0);
            assert!(matches!(path.last(), Some(Segment::Close)));
            let (x0, y0, x1, y1) = bounds(&path);
            assert!(x0 >= rect.x - 1e-9 && y0 >= rect.y - 1e-9);
            assert!(x1 <= rect.max_x() + 1e-9 && y1 <= rect.max_y() + 1e-9);
        }
    }

    #[test]
    fn continuous_corner_profile_is_shared_at_every_radius() {
        let curves = continuous_corner(26.0).unwrap();
        assert_eq!(curves[0][0].y, 26.0 * CONTINUOUS_REACH);
        assert_eq!(curves[0][1].y, 26.0 * CONTINUOUS[7][1]);
        assert_eq!(curves[2][3].x, 26.0 * CONTINUOUS_REACH);
        let scaled = continuous_corner(13.0).unwrap();
        for (original, half) in curves.iter().flatten().zip(scaled.iter().flatten()) {
            assert!((original.x - half.x * 2.0).abs() < 1e-9);
            assert!((original.y - half.y * 2.0).abs() < 1e-9);
        }
        assert!(continuous_corner(0.0).is_none());
        assert!(continuous_corner(f64::NAN).is_none());
    }

    #[test]
    fn continuous_corners_shrink_to_fit_small_rects() {
        let path = rounded_rect(ShapeFamily::Rounded, Rect::new(0.0, 0.0, 40.0, 40.0), 26.0);
        let Segment::Move { to } = path[0] else {
            panic!()
        };
        assert!((to.x - 20.0).abs() < 1e-9);
    }

    #[test]
    fn cut_corners_meet_at_the_vertex() {
        let path = outline(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Corners([Treatment::Cut; 4]),
            false,
        );
        assert_eq!(path.len(), 6);
        assert_eq!(
            path[1],
            Segment::Line {
                to: Point::new(10.0, 0.0)
            }
        );
    }

    #[test]
    fn json_boundary() {
        let both = handle("");
        assert_eq!(both["squared"]["crown"], 0.0);
        assert_eq!(both["rounded"]["railSeat"], 10.0);
        let reply = handle(
            r#"{"family":"squared","outline":{"rect":{"x":0,"y":0,"width":50,"height":30},"corners":[{"kind":"convex","value":26},{"kind":"cut"},{"kind":"concave","value":8},{"kind":"convex","value":1}]}}"#,
        );
        assert_eq!(reply["tokens"]["family"], "squared");
        assert_eq!(reply["outline"][0]["to"]["x"], 0.0);
        assert_eq!(handle(r#"{"family":"oval"}"#)["error"], "unknownFamily");
        assert_eq!(handle("nope")["error"], "invalidRequest");
    }
}
