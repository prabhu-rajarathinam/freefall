//! Guide/overlay ink: the shapes the brain asks a drawing-capable client to
//! show, parsed from the wire, mapped from frame pixels to screen physical
//! pixels, clipped and given lifetimes.
//!
//! Everything here is OS-neutral data and pure logic, shared by the core
//! session (which parses `ink.draw` events and draw lines and hands
//! [`DrawUpdate`]s to the overlay sink) and the Windows overlay window (which
//! owns a [`Drawing`] and renders it).

use std::fmt;

use crate::protocol::InkDraw;

/// The default Guide ink color (`#4285ff`, the protocol's ink example).
pub const GUIDE_COLOR: Color = Color {
    r: 0x42,
    g: 0x85,
    b: 0xff,
    a: 0xff,
};
/// How long a mark stays on screen without `ttl_ms` or `keep` (seconds):
/// the macOS app's `BuddyModel.guideInkSeconds`.
pub const DEFAULT_TTL_S: f64 = 6.0;
/// The last part of a mark's life over which it fades out (seconds).
pub const FADE_S: f64 = 0.8;
/// The most marks on screen at once (the protocol's client limit); the oldest
/// one goes first.
pub const MAX_MARKS: usize = 24;
/// Radius of a point marker's ring, in frame-to-screen scaled pixels.
pub const POINT_RADIUS: f64 = 14.0;
/// `#RRGGBBAA` colors more transparent than this are refused (as in draw.py).
pub const MIN_ALPHA: u8 = 0x40;
/// The most points in a stroke (protocol limit) and moves in a pen line.
pub const MAX_STROKE_POINTS: usize = 48;
/// The most relative moves in a `pen` or `marker` line (protocol limit).
pub const MAX_INK_MOVES: usize = 64;
/// The widest stroke a drawing may ask for, in points (protocol limit).
pub const MAX_WIDTH_PT: f64 = 24.0;

// ------------------------------------------------------------------ color

/// A straight-alpha RGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

const NAMED_COLORS: [(&str, u32); 15] = [
    ("red", 0xff3b30),
    ("orange", 0xff9500),
    ("yellow", 0xffcc00),
    ("green", 0x34c759),
    ("mint", 0x00c7be),
    ("teal", 0x30b0c7),
    ("cyan", 0x32ade6),
    ("blue", 0x007aff),
    ("indigo", 0x5856d6),
    ("purple", 0xaf52de),
    ("pink", 0xff2d55),
    ("brown", 0xa2845e),
    ("gray", 0x8e8e93),
    ("white", 0xffffff),
    ("black", 0x000000),
];

impl Color {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Color {
        Color { r, g, b, a }
    }

    /// A color name (`red`, `yellow`, ...) or `#RRGGBB` / `#RRGGBBAA`.
    /// `#RRGGBBAA` below [`MIN_ALPHA`] is refused, as the brain refuses it.
    pub fn parse(text: &str) -> Option<Color> {
        let t = text.trim();
        if let Some(hex) = t.strip_prefix('#') {
            if hex.len() != 6 && hex.len() != 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
            let a = if hex.len() == 8 { byte(6)? } else { 0xff };
            if a < MIN_ALPHA {
                return None;
            }
            return Some(Color::new(byte(0)?, byte(2)?, byte(4)?, a));
        }
        let lower = t.to_ascii_lowercase();
        NAMED_COLORS
            .iter()
            .find(|(name, _)| *name == lower)
            .map(|(_, rgb)| Color::new((rgb >> 16) as u8, (rgb >> 8) as u8, *rgb as u8, 0xff))
    }

    /// The color at `opacity` (0..=1) as GDI+'s `0xAARRGGBB`.
    pub fn argb(&self, opacity: f32) -> u32 {
        let alpha = (f32::from(self.a) * opacity.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u32;
        (alpha << 24) | (u32::from(self.r) << 16) | (u32::from(self.g) << 8) | u32::from(self.b)
    }
}

// ------------------------------------------------------------------ mapping

/// How the pixels of one frame map to the screen in physical pixels.
///
/// `region` is `[x, y, w, h]`, the part of the screen (in physical pixels,
/// which may have a negative origin on a multi-monitor desktop) that the
/// frame shows; `frame` is `[width, height]` of the frame in pixels. A frame
/// coordinate maps linearly (`region.x + x * region.w / frame.w`), so the
/// frame's rectangle `(0, 0, frame.w, frame.h)` covers `region` exactly (the
/// same edge mapping the macOS overlay uses for ink).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    pub region: [f64; 4],
    pub frame: [u32; 2],
}

impl From<crate::plan::Mapping> for Mapping {
    /// The session's capture mapping (frame pixels to the captured region in
    /// physical pixels) as the overlay's mapping.
    fn from(m: crate::plan::Mapping) -> Mapping {
        Mapping {
            region: m.region,
            frame: m.frame,
        }
    }
}

impl Mapping {
    /// The screen rectangle the frame covers, or `None` for an empty or
    /// non-finite mapping.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let [x, y, w, h] = self.region;
        let [fw, fh] = self.frame;
        let usable = fw > 0 && fh > 0 && w > 0.0 && h > 0.0 && [x, y, w, h].iter().all(|v| v.is_finite());
        usable.then_some(self.region)
    }

    /// Physical pixels per frame pixel, `[x, y]`.
    pub fn scale(&self) -> Option<[f64; 2]> {
        let b = self.bounds()?;
        Some([b[2] / f64::from(self.frame[0]), b[3] / f64::from(self.frame[1])])
    }

    /// One frame pixel position in screen physical pixels (not bounded by
    /// the frame; clipping happens when a shape is added to a [`Drawing`]).
    pub fn to_screen(&self, x: f64, y: f64) -> Option<[f64; 2]> {
        let [sx, sy] = self.scale()?;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        Some([self.region[0] + x * sx, self.region[1] + y * sy])
    }
}

// ------------------------------------------------------------------ shapes

/// One shape in pixels: frame pixels as the brain sends it, screen physical
/// pixels once a [`Drawing`] has mapped it. Never holds a non-finite or
/// empty geometry (the parsers and [`Drawing::add`] refuse those).
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// A marker ring around a point (Guide's `point`).
    Point {
        x: f64,
        y: f64,
    },
    Circle {
        x: f64,
        y: f64,
        r: f64,
    },
    Arrow {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    /// A box outline (`box`, `rect`, `inspect`).
    Rect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    /// A translucent rectangle with an outline (`highlight`).
    Highlight {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    Line {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    /// A pen, marker or stroke path: at least two points.
    Stroke {
        points: Vec<[f64; 2]>,
    },
}

impl Shape {
    fn is_finite(&self) -> bool {
        let ok = |v: f64| v.is_finite();
        match self {
            Shape::Point { x, y } => ok(*x) && ok(*y),
            Shape::Circle { x, y, r } => ok(*x) && ok(*y) && ok(*r) && *r > 0.0,
            Shape::Arrow { x1, y1, x2, y2 } | Shape::Line { x1, y1, x2, y2 } => {
                [*x1, *y1, *x2, *y2].into_iter().all(ok) && !same_point([*x1, *y1], [*x2, *y2])
            }
            Shape::Rect { x, y, w, h } | Shape::Highlight { x, y, w, h } => {
                [*x, *y, *w, *h].into_iter().all(ok) && *w > 0.0 && *h > 0.0
            }
            Shape::Stroke { points } => {
                points.len() >= 2
                    && points.iter().all(|p| p[0].is_finite() && p[1].is_finite())
                    && points.windows(2).any(|pair| !same_point(pair[0], pair[1]))
            }
        }
    }
}

fn same_point(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() <= 1e-9 && (a[1] - b[1]).abs() <= 1e-9
}

/// A parsed draw request: a shape in frame pixels and how long it stays.
#[derive(Debug, Clone, PartialEq)]
pub struct Draw {
    pub shape: Shape,
    pub color: Color,
    /// `ttl_ms` from an `ink.draw` event; `None` uses [`DEFAULT_TTL_S`]
    /// unless `keep` is set.
    pub ttl_ms: Option<u64>,
    /// Stays until erased or cleared, never times out.
    pub keep: bool,
    /// `@id` / `id=`: a later drawing with the same id replaces this one.
    pub id: Option<String>,
    /// Stroke width in points (1..=24); `None` uses the shape's default.
    pub width: Option<f64>,
}

/// One protocol draw instruction, after parsing.
#[derive(Debug, Clone, PartialEq)]
pub enum Ink {
    /// `clear`: every drawing goes at once.
    Clear,
    Draw(Draw),
}

/// One drawing change from a task session to the screen: what the session
/// hands the overlay sink. Plain `Send + Sync` data; map it onto a [`Drawing`]
/// with [`Drawing::apply_update`] at the overlay's clock.
#[derive(Debug, Clone, PartialEq)]
pub enum DrawUpdate {
    /// A parsed `ink.draw` event or draw line, with the mapping of the frame
    /// it is drawn on (frame pixels to screen physical pixels, in the same
    /// units as the captured region).
    Ink { ink: Ink, mapping: Mapping },
    /// Remove every mark: a `clear` line/event, or the task ended or was
    /// stopped (done, Esc twice, Stop, timeout).
    Clear,
}

// ------------------------------------------------------------------ marks

/// One drawing on screen: shape and clip rectangle in screen physical pixels,
/// with its lifetime on the caller's clock (seconds, see [`Overlay::now`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub shape: Shape,
    pub color: Color,
    /// Stroke width in physical pixels (already scaled from points).
    pub width: f64,
    /// Frame pixel to physical pixel scale, for marker rings.
    pub scale: f64,
    /// When it was added (seconds on the [`Drawing`]'s clock).
    pub born: f64,
    /// When it is gone; `None` for a kept drawing.
    pub expires: Option<f64>,
    /// How long before `expires` the fade-out starts.
    pub fade: f64,
    /// The screen rectangle marks are drawn inside: the frame's bounds.
    pub clip: [f64; 4],
    pub id: Option<String>,
}

impl Mark {
    /// 1 until the fade starts, then linear down to 0 at `expires`.
    pub fn opacity(&self, now: f64) -> f32 {
        let Some(until) = self.expires else { return 1.0 };
        let left = until - now;
        if left <= 0.0 {
            0.0
        } else if self.fade <= 0.0 || left >= self.fade {
            1.0
        } else {
            (left / self.fade) as f32
        }
    }

    pub fn expired(&self, now: f64) -> bool {
        self.expires.is_some_and(|until| now >= until)
    }
}

// ------------------------------------------------------------------ drawing

/// The marks on screen. Pure data: add parsed [`Ink`] with a [`Mapping`] and
/// the current time in seconds, let old marks fade and expire, or clear.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Drawing {
    marks: Vec<Mark>,
}

impl Drawing {
    pub fn new() -> Drawing {
        Drawing::default()
    }

    /// Oldest first (newest drawn on top).
    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    /// Removes every mark; true when there was anything to remove.
    pub fn clear(&mut self) -> bool {
        let had = !self.marks.is_empty();
        self.marks.clear();
        had
    }

    /// Applies one parsed instruction: `clear`, or map, clip and add a shape.
    /// Returns true when the drawing changed (a mark was added or cleared).
    /// Malformed shapes and shapes entirely outside the frame are ignored.
    pub fn add(&mut self, ink: &Ink, map: &Mapping, now: f64) -> bool {
        match ink {
            Ink::Clear => self.clear(),
            Ink::Draw(draw) => self.add_draw(draw, map, now),
        }
    }

    /// Applies one session [`DrawUpdate`] at `now` on this drawing's clock:
    /// maps frame pixels to screen physical pixels, clips to the frame's
    /// bounds, sets the lifetime (`ttl_ms`, `keep` or 6 s) and replaces a
    /// mark with the same `@id`. A [`DrawUpdate::Clear`] removes every mark.
    /// Returns true when the drawing changed.
    pub fn apply_update(&mut self, update: &DrawUpdate, now: f64) -> bool {
        match update {
            DrawUpdate::Clear => self.clear(),
            DrawUpdate::Ink { ink, mapping } => self.add(ink, mapping, now),
        }
    }

    fn add_draw(&mut self, draw: &Draw, map: &Mapping, now: f64) -> bool {
        let Some(bounds) = map.bounds() else { return false };
        let Some(scale) = map.scale().map(|[sx, sy]| (sx + sy) / 2.0) else {
            return false;
        };
        if !now.is_finite() {
            return false;
        }
        let ttl = draw.ttl_ms.map_or(DEFAULT_TTL_S, |ms| ms as f64 / 1000.0);
        let expires = if draw.keep { None } else { Some(now + ttl.max(0.0)) };
        if expires.is_some_and(|until| until <= now) {
            return false; // ttl_ms: 0 never shows
        }
        let Some(shape) = map_shape(&draw.shape, map).and_then(|s| clip_shape(s, bounds)) else {
            return false;
        };
        let width = draw
            .width
            .unwrap_or_else(|| default_width(&draw.shape))
            .clamp(1.0, MAX_WIDTH_PT)
            * scale;
        if let Some(id) = &draw.id {
            self.marks.retain(|m| m.id.as_deref() != Some(id.as_str()));
        }
        while self.marks.len() >= MAX_MARKS {
            self.marks.remove(0);
        }
        self.marks.push(Mark {
            shape,
            color: draw.color,
            width: width.max(1.0),
            scale,
            born: now,
            expires,
            fade: FADE_S,
            clip: bounds,
            id: draw.id.clone(),
        });
        true
    }

    /// Drops every mark that has expired at `now`; true when any was removed.
    pub fn expire(&mut self, now: f64) -> bool {
        let before = self.marks.len();
        self.marks.retain(|m| !m.expired(now));
        self.marks.len() != before
    }

    /// When the picture next changes by itself (a fade starts or a mark
    /// expires), or `None` when only `clear`/`add` can change it.
    pub fn next_deadline(&self, now: f64) -> Option<f64> {
        self.marks
            .iter()
            .filter_map(|m| {
                let until = m.expires?;
                let fade_start = until - m.fade;
                if now < fade_start {
                    Some(fade_start)
                } else if now < until {
                    Some(until)
                } else {
                    None
                }
            })
            .reduce(f64::min)
    }
}

fn default_width(shape: &Shape) -> f64 {
    match shape {
        Shape::Rect { .. } | Shape::Highlight { .. } => 2.5,
        Shape::Point { .. } | Shape::Circle { .. } | Shape::Arrow { .. } | Shape::Line { .. } => 3.0,
        Shape::Stroke { .. } => 3.0,
    }
}

fn map_shape(shape: &Shape, map: &Mapping) -> Option<Shape> {
    if !shape.is_finite() {
        return None;
    }
    let [sx, sy] = map.scale()?;
    let s = (sx + sy) / 2.0;
    let at = |x: f64, y: f64| map.to_screen(x, y);
    let line =
        |x1: f64, y1: f64, x2: f64, y2: f64| -> Option<([f64; 2], [f64; 2])> { Some((at(x1, y1)?, at(x2, y2)?)) };
    Some(match shape {
        Shape::Point { x, y } => {
            let [px, py] = at(*x, *y)?;
            Shape::Point { x: px, y: py }
        }
        Shape::Circle { x, y, r } => {
            let [px, py] = at(*x, *y)?;
            Shape::Circle { x: px, y: py, r: r * s }
        }
        Shape::Arrow { x1, y1, x2, y2 } => {
            let (a, b) = line(*x1, *y1, *x2, *y2)?;
            Shape::Arrow {
                x1: a[0],
                y1: a[1],
                x2: b[0],
                y2: b[1],
            }
        }
        Shape::Line { x1, y1, x2, y2 } => {
            let (a, b) = line(*x1, *y1, *x2, *y2)?;
            Shape::Line {
                x1: a[0],
                y1: a[1],
                x2: b[0],
                y2: b[1],
            }
        }
        Shape::Rect { x, y, w, h } => {
            let [px, py] = at(*x, *y)?;
            Shape::Rect {
                x: px,
                y: py,
                w: w * sx,
                h: h * sy,
            }
        }
        Shape::Highlight { x, y, w, h } => {
            let [px, py] = at(*x, *y)?;
            Shape::Highlight {
                x: px,
                y: py,
                w: w * sx,
                h: h * sy,
            }
        }
        Shape::Stroke { points } => Shape::Stroke {
            points: points.iter().map(|p| at(p[0], p[1])).collect::<Option<Vec<_>>>()?,
        },
    })
}

/// Clips a shape already in screen physical pixels to the frame's bounds
/// `[x, y, w, h]`: rectangles are intersected, segments clipped
/// (Liang-Barsky), points and circles dropped when they miss the bounds
/// (circles that reach into the bounds are kept; the renderer clips them).
fn clip_shape(shape: Shape, bounds: [f64; 4]) -> Option<Shape> {
    let [bx, by, bw, bh] = bounds;
    let (x0, y0, x1, y1) = (bx, by, bx + bw, by + bh);
    match shape {
        Shape::Point { x, y } => (x >= x0 && x <= x1 && y >= y0 && y <= y1).then_some(Shape::Point { x, y }),
        Shape::Circle { x, y, r } => {
            (x + r > x0 && x - r < x1 && y + r > y0 && y - r < y1).then_some(Shape::Circle { x, y, r })
        }
        Shape::Rect { x, y, w, h } => {
            let nx0 = x.max(x0);
            let ny0 = y.max(y0);
            let nx1 = (x + w).min(x1);
            let ny1 = (y + h).min(y1);
            ((nx1 - nx0) > 1e-9 && (ny1 - ny0) > 1e-9).then_some(Shape::Rect {
                x: nx0,
                y: ny0,
                w: nx1 - nx0,
                h: ny1 - ny0,
            })
        }
        Shape::Highlight { x, y, w, h } => {
            let nx0 = x.max(x0);
            let ny0 = y.max(y0);
            let nx1 = (x + w).min(x1);
            let ny1 = (y + h).min(y1);
            ((nx1 - nx0) > 1e-9 && (ny1 - ny0) > 1e-9).then_some(Shape::Highlight {
                x: nx0,
                y: ny0,
                w: nx1 - nx0,
                h: ny1 - ny0,
            })
        }
        Shape::Line {
            x1: ax,
            y1: ay,
            x2: bx,
            y2: by,
        } => {
            let (a, b) = clip_segment([ax, ay], [bx, by], bounds)?;
            (!same_point(a, b)).then_some(Shape::Line {
                x1: a[0],
                y1: a[1],
                x2: b[0],
                y2: b[1],
            })
        }
        Shape::Arrow {
            x1: ax,
            y1: ay,
            x2: bx,
            y2: by,
        } => {
            let (a, b) = clip_segment([ax, ay], [bx, by], bounds)?;
            (!same_point(a, b)).then_some(Shape::Arrow {
                x1: a[0],
                y1: a[1],
                x2: b[0],
                y2: b[1],
            })
        }
        Shape::Stroke { points } => {
            let mut out: Vec<[f64; 2]> = Vec::with_capacity(points.len());
            for pair in points.windows(2) {
                let Some((a, b)) = clip_segment(pair[0], pair[1], bounds) else {
                    continue;
                };
                if same_point(a, b) {
                    continue;
                }
                if out.last().is_none_or(|last| !same_point(*last, a)) {
                    out.push(a);
                }
                out.push(b);
            }
            let has_length = out.windows(2).any(|pair| !same_point(pair[0], pair[1]));
            has_length.then_some(Shape::Stroke { points: out })
        }
    }
}

/// Liang-Barsky: the part of segment `p`-`q` inside `[x, y, w, h]`.
fn clip_segment(p: [f64; 2], q: [f64; 2], bounds: [f64; 4]) -> Option<([f64; 2], [f64; 2])> {
    let [bx, by, bw, bh] = bounds;
    let (xmin, ymin, xmax, ymax) = (bx, by, bx + bw, by + bh);
    let (dx, dy) = (q[0] - p[0], q[1] - p[1]);
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    for (pk, qk) in [
        (-dx, p[0] - xmin),
        (dx, xmax - p[0]),
        (-dy, p[1] - ymin),
        (dy, ymax - p[1]),
    ] {
        if pk == 0.0 {
            if qk < 0.0 {
                return None;
            }
        } else {
            let r = qk / pk;
            if pk < 0.0 {
                if r > t1 {
                    return None;
                }
                t0 = t0.max(r);
            } else {
                if r < t0 {
                    return None;
                }
                t1 = t1.min(r);
            }
        }
    }
    if t0 > t1 {
        return None;
    }
    // Snap endpoints that land on a bound up to rounding error, so a clipped
    // edge is exactly the frame's edge.
    let snap = |v: f64, lo: f64, hi: f64| {
        if (v - lo).abs() < 1e-9 {
            lo
        } else if (v - hi).abs() < 1e-9 {
            hi
        } else {
            v
        }
    };
    let a = [snap(p[0] + t0 * dx, xmin, xmax), snap(p[1] + t0 * dy, ymin, ymax)];
    let b = [snap(p[0] + t1 * dx, xmin, xmax), snap(p[1] + t1 * dy, ymin, ymax)];
    Some((a, b))
}

// ------------------------------------------------------------------ parsing

/// Parses one `ink.draw` brain event: the JSON envelope
/// `{"type":"ink.draw","data":{"shape":...,"params":{...},"color":...,"ttl_ms":...}}`.
/// Unknown, malformed and unsupported shapes (`text`) are errors, which
/// callers ignore.
pub fn parse_ink(text: &str) -> Result<Ink, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("bad ink JSON: {e}"))?;
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or("ink event has no type")?;
    if kind != "ink.draw" {
        return Err(format!("not an ink.draw event: {kind}"));
    }
    let data = value.get("data").ok_or("ink.draw has no data")?;
    parse_ink_data(data)
}

/// Parses one decoded `ink.draw` brain event ([`InkDraw`]) as an [`Ink`].
pub fn ink_from_event(event: &InkDraw) -> Result<Ink, String> {
    let mut data = serde_json::Map::new();
    data.insert("shape".into(), serde_json::Value::String(event.shape.clone()));
    data.insert("params".into(), serde_json::Value::Object(event.params.clone()));
    if let Some(color) = &event.color {
        data.insert("color".into(), serde_json::Value::String(color.clone()));
    }
    if let Some(ttl_ms) = event.ttl_ms {
        data.insert("ttl_ms".into(), serde_json::Value::from(ttl_ms));
    }
    parse_ink_data(&serde_json::Value::Object(data))
}

/// Parses the `data` object of one `ink.draw` event (see [`parse_ink`]).
pub fn parse_ink_data(data: &serde_json::Value) -> Result<Ink, String> {
    let obj = data.as_object().ok_or("ink.draw data is not an object")?;
    let shape = obj
        .get("shape")
        .and_then(serde_json::Value::as_str)
        .ok_or("ink.draw has no shape")?;
    let params = match obj.get("params") {
        None | Some(serde_json::Value::Null) => serde_json::Map::new(),
        Some(serde_json::Value::Object(map)) => map.clone(),
        Some(_) => return Err("ink.draw params is not an object".into()),
    };
    let color = match obj.get("color") {
        None | Some(serde_json::Value::Null) => GUIDE_COLOR,
        Some(serde_json::Value::String(s)) => Color::parse(s).ok_or_else(|| format!("bad ink color {s:?}"))?,
        Some(_) => return Err("ink.draw color is not a string".into()),
    };
    let ttl_ms = match obj.get("ttl_ms") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or("ttl_ms must be a non-negative integer")?),
    };
    if shape == "clear" {
        return Ok(Ink::Clear);
    }
    let shape = parse_ink_shape(shape, &params)?;
    Ok(Ink::Draw(Draw {
        shape,
        color,
        ttl_ms,
        keep: false,
        id: None,
        width: None,
    }))
}

fn number(params: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<f64, String> {
    let v = params.get(key).ok_or_else(|| format!("missing {key}"))?;
    v.as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| format!("{key} is not a number"))
}

fn opt_number(params: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<Option<f64>, String> {
    match params.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| format!("{key} is not a number")),
    }
}

fn positive(v: f64, what: &str) -> Result<f64, String> {
    if v > 0.0 {
        Ok(v)
    } else {
        Err(format!("{what} must be positive"))
    }
}

fn ink_pairs(value: &serde_json::Value, key: &str) -> Result<Vec<[f64; 2]>, String> {
    let list = value.as_array().ok_or_else(|| format!("{key} is not a list"))?;
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let pair = item
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| format!("{key} needs [x, y] pairs"))?;
        let x = pair[0]
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| format!("{key} has a bad number"))?;
        let y = pair[1]
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| format!("{key} has a bad number"))?;
        out.push([x, y]);
    }
    Ok(out)
}

/// The `shape` and `params` of an `ink.draw` event, as a frame-pixel shape.
fn parse_ink_shape(shape: &str, p: &serde_json::Map<String, serde_json::Value>) -> Result<Shape, String> {
    match shape {
        "point" => Ok(Shape::Point {
            x: number(p, "x")?,
            y: number(p, "y")?,
        }),
        "circle" => {
            let x = number(p, "x")?;
            let y = number(p, "y")?;
            if let Some(r) = opt_number(p, "r")? {
                return Ok(Shape::Circle {
                    x,
                    y,
                    r: positive(r, "r")?,
                });
            }
            // A bounding box, as the live companion's locate sends: x, y, w, h.
            let w = positive(number(p, "w")?, "w")?;
            let h = positive(number(p, "h")?, "h")?;
            Ok(Shape::Circle {
                x: x + w / 2.0,
                y: y + h / 2.0,
                r: w.min(h) / 2.0,
            })
        }
        "rect" | "box" => Ok(Shape::Rect {
            x: number(p, "x")?,
            y: number(p, "y")?,
            w: positive(number(p, "w")?, "w")?,
            h: positive(number(p, "h")?, "h")?,
        }),
        "highlight" => Ok(Shape::Highlight {
            x: number(p, "x")?,
            y: number(p, "y")?,
            w: positive(number(p, "w")?, "w")?,
            h: positive(number(p, "h")?, "h")?,
        }),
        "arrow" | "line" => {
            let (x1, y1, x2, y2) = (number(p, "x1")?, number(p, "y1")?, number(p, "x2")?, number(p, "y2")?);
            if same_point([x1, y1], [x2, y2]) {
                return Err(format!("{shape} needs two different points"));
            }
            Ok(if shape == "arrow" {
                Shape::Arrow { x1, y1, x2, y2 }
            } else {
                Shape::Line { x1, y1, x2, y2 }
            })
        }
        "pen" | "marker" | "stroke" | "polyline" => {
            if let Some(pts) = p.get("pts") {
                let pts = ink_pairs(pts, "pts")?;
                if pts.len() < 2 || pts.len() > MAX_STROKE_POINTS {
                    return Err(format!("stroke needs 2-{MAX_STROKE_POINTS} points"));
                }
                if !pts.windows(2).any(|pair| !same_point(pair[0], pair[1])) {
                    return Err("stroke has no length".into());
                }
                return Ok(Shape::Stroke { points: pts });
            }
            let (mut x, mut y) = (number(p, "x")?, number(p, "y")?);
            let moves_val = p.get("moves").ok_or("pen needs pts or x, y and moves")?;
            let moves = ink_pairs(moves_val, "moves")?;
            if moves.is_empty() || moves.len() > MAX_INK_MOVES {
                return Err(format!("pen needs 1-{MAX_INK_MOVES} moves"));
            }
            let mut points = Vec::with_capacity(moves.len() + 1);
            points.push([x, y]);
            for [dx, dy] in &moves {
                x += dx;
                y += dy;
                points.push([x, y]);
            }
            if !points.windows(2).any(|pair| !same_point(pair[0], pair[1])) {
                return Err("pen path has no length".into());
            }
            Ok(Shape::Stroke { points })
        }
        "text" => Err("unsupported ink shape: text".into()),
        other => Err(format!("unknown ink shape {other:?}")),
    }
}

/// Splits a draw line's arguments on spaces and commas, keeping quoted
/// strings as one token (with their quotes).
fn tokens(rest: &str) -> Result<Vec<String>, String> {
    let cs: Vec<char> = rest.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        while i < cs.len() && (cs[i].is_whitespace() || cs[i] == ',') {
            i += 1;
        }
        if i >= cs.len() {
            break;
        }
        if cs[i] == '"' || cs[i] == '\'' {
            let quote = cs[i];
            let start = i;
            i += 1;
            let mut closed = false;
            while i < cs.len() {
                if cs[i] == '\\' {
                    i += 2;
                    continue;
                }
                if cs[i] == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated quoted string".into());
            }
            out.push(cs[start..i].iter().collect());
        } else {
            let start = i;
            while i < cs.len() && !cs[i].is_whitespace() && cs[i] != ',' {
                i += 1;
            }
            out.push(cs[start..i].iter().collect());
        }
    }
    Ok(out)
}

fn parse_id(name: &str) -> Result<String, String> {
    let ok = !name.is_empty()
        && name.len() <= 24
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(name.to_string())
    } else {
        Err(format!("bad drawing id {name:?}: 1-24 letters, digits, - or _"))
    }
}

/// Whether `verb` (lowercase) is one of the brain's draw verbs or aliases
/// (`src/freefall/draw.py`): `box`, `highlight`, `circle`, `ellipse`, `line`,
/// `arrow`, `stroke`, `step`, `label`, `card`, `text`, `pen`, `marker`,
/// `erase`, `answer`, `clear` and the aliases `rect`, `rectangle`, `oval`,
/// `polyline`, `highlighter`, `badge`, `eraser`, `callout`. None of them ever
/// posts input; [`parse_draw_line`] draws the ones this overlay supports and
/// the rest are acknowledged as no-ops.
pub fn is_draw_verb(verb: &str) -> bool {
    matches!(
        verb,
        "box"
            | "highlight"
            | "circle"
            | "ellipse"
            | "line"
            | "arrow"
            | "stroke"
            | "step"
            | "label"
            | "card"
            | "text"
            | "pen"
            | "marker"
            | "erase"
            | "answer"
            | "clear"
            | "rect"
            | "rectangle"
            | "oval"
            | "polyline"
            | "highlighter"
            | "badge"
            | "eraser"
            | "callout"
    )
}

/// Parses one draw line (`box`, `highlight`, `circle`, `arrow`, `line`,
/// `stroke`, `pen`, `marker`, `point`, `clear` and the `rect`/`rectangle`/
/// `polyline` aliases) from a `computer.commands` line, as the brain's
/// `src/freefall/draw.py` writes it. Coordinates are frame pixels. Options:
/// `color=NAME|#RRGGBB[AA]` (or a bare color name), `width=1..24`, `keep`,
/// `@id` / `id=NAME`; `straight` and `speed=...` are accepted and ignored.
/// A quoted label is accepted and ignored. Text, cards, steps, labels, erase,
/// answer cards and `#N` element placement are refused (errors).
pub fn parse_draw_line(line: &str) -> Result<Ink, String> {
    let toks = tokens(line)?;
    let Some(first) = toks.first() else {
        return Err("empty draw line".into());
    };
    let verb = first.to_ascii_lowercase();
    if verb == "clear" {
        return if toks.len() == 1 {
            Ok(Ink::Clear)
        } else {
            Err("clear takes no arguments".into())
        };
    }
    let labelled = matches!(
        verb.as_str(),
        "box" | "highlight" | "rect" | "rectangle" | "circle" | "arrow" | "line" | "point"
    );
    let mut nums = Vec::new();
    let mut i = 1;
    while i < toks.len() {
        let t = &toks[i];
        if t.starts_with('"') || t.starts_with('\'') {
            break;
        }
        match t.parse::<f64>() {
            Ok(v) if v.is_finite() => {
                nums.push(v);
                i += 1;
            }
            _ => break,
        }
    }
    // An optional quoted label, which this overlay does not draw.
    if i < toks.len() && (toks[i].starts_with('"') || toks[i].starts_with('\'')) {
        if !labelled {
            return Err(format!("{verb} takes no text"));
        }
        i += 1;
    }
    let mut color = GUIDE_COLOR;
    let mut keep = false;
    let mut id: Option<String> = None;
    let mut width: Option<f64> = None;
    while i < toks.len() {
        let t = &toks[i];
        if let Some(name) = t.strip_prefix('@') {
            id = Some(parse_id(name)?);
        } else if let Some((key, value)) = t.split_once('=') {
            match key.to_ascii_lowercase().as_str() {
                "color" | "colour" => color = Color::parse(value).ok_or_else(|| format!("bad color {value:?}"))?,
                "width" => {
                    let w = value
                        .parse::<f64>()
                        .ok()
                        .filter(|w| w.is_finite() && (1.0..=MAX_WIDTH_PT).contains(w))
                        .ok_or_else(|| format!("width must be 1-{MAX_WIDTH_PT}"))?;
                    width = Some(w.round());
                }
                "id" => id = Some(parse_id(value)?),
                "speed" => {
                    let ok = matches!(value.to_ascii_lowercase().as_str(), "slow" | "normal" | "fast")
                        || value.parse::<f64>().is_ok_and(|v| (50.0..=4000.0).contains(&v));
                    if !ok {
                        return Err(format!("bad speed {value:?}"));
                    }
                }
                _ => return Err(format!("unsupported option {t:?}")),
            }
        } else if t.eq_ignore_ascii_case("keep") {
            keep = true;
        } else if t.eq_ignore_ascii_case("straight") && verb == "arrow" {
            // Every arrow this overlay draws is straight.
        } else if let Some(c) = Color::parse(t) {
            color = c;
        } else {
            return Err(format!("unknown option {t:?}"));
        }
        i += 1;
    }

    let count = |n: usize| -> Result<(), String> {
        if nums.len() == n {
            Ok(())
        } else {
            Err(format!("{verb} needs {n} numbers, got {}", nums.len()))
        }
    };
    let shape = match verb.as_str() {
        "box" | "rect" | "rectangle" | "highlight" => {
            count(4)?;
            let (x, y, w, h) = (nums[0], nums[1], positive(nums[2], "w")?, positive(nums[3], "h")?);
            if verb == "highlight" {
                Shape::Highlight { x, y, w, h }
            } else {
                Shape::Rect { x, y, w, h }
            }
        }
        "circle" => {
            count(3)?;
            Shape::Circle {
                x: nums[0],
                y: nums[1],
                r: positive(nums[2], "r")?,
            }
        }
        "arrow" | "line" => {
            count(4)?;
            let (x1, y1, x2, y2) = (nums[0], nums[1], nums[2], nums[3]);
            if same_point([x1, y1], [x2, y2]) {
                return Err(format!("{verb} needs two different points"));
            }
            if verb == "arrow" {
                Shape::Arrow { x1, y1, x2, y2 }
            } else {
                Shape::Line { x1, y1, x2, y2 }
            }
        }
        "stroke" => {
            if nums.len() % 2 != 0 || !(4..=2 * MAX_STROKE_POINTS).contains(&nums.len()) {
                return Err(format!("stroke needs 2-{MAX_STROKE_POINTS} points"));
            }
            let points: Vec<[f64; 2]> = nums.chunks_exact(2).map(|p| [p[0], p[1]]).collect();
            if !points.windows(2).any(|pair| !same_point(pair[0], pair[1])) {
                return Err("stroke has no length".into());
            }
            Shape::Stroke { points }
        }
        "pen" | "marker" => {
            if nums.len() % 2 != 0 || nums.len() < 4 || (nums.len() - 2) / 2 > MAX_INK_MOVES {
                return Err(format!("{verb} needs X Y and 1-{MAX_INK_MOVES} moves DX DY"));
            }
            let (mut x, mut y) = (nums[0], nums[1]);
            let mut points = vec![[x, y]];
            for pair in nums[2..].chunks_exact(2) {
                x += pair[0];
                y += pair[1];
                points.push([x, y]);
            }
            if !points.windows(2).any(|pair| !same_point(pair[0], pair[1])) {
                return Err(format!("{verb} path has no length"));
            }
            if verb == "marker" && width.is_none() {
                width = Some(14.0);
            }
            Shape::Stroke { points }
        }
        "point" => {
            count(2)?;
            Shape::Point { x: nums[0], y: nums[1] }
        }
        _ => return Err(format!("unsupported draw line {verb:?}")),
    };
    Ok(Ink::Draw(Draw {
        shape,
        color,
        ttl_ms: None,
        keep,
        id,
        width,
    }))
}

impl fmt::Display for Ink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ink::Clear => write!(f, "clear"),
            Ink::Draw(d) => write!(f, "{:?}", d.shape),
        }
    }
}
