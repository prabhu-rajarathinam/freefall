//! The Guide/companion overlay: ink the brain draws on top of the screen, and
//! the click-through window that shows it.
//!
//! Everything that decides *what* is on screen is OS-neutral and tested on
//! any OS (the Win32 code is the `imp` module at the bottom, compiled on
//! Windows only):
//!
//! - [`Shape`] and [`Ink`]: the shapes the brain asks for, in frame pixels.
//! - [`Mapping`]: frame pixels to screen physical pixels (the region the frame
//!   shows plus the frame's size), mapped the way the macOS overlay maps ink.
//! - [`Drawing`]: the marks currently on screen, already mapped and clipped to
//!   the frame's bounds, with lifetimes (a default of 6 s, fading over the last
//!   0.8 s, or a `ttl_ms`, or `keep`), expiry, replacement by `@id`, a cap of
//!   24 marks, and `clear`.
//! - [`parse_ink`]: one `ink.draw` brain event (the `InkDraw` schema of
//!   `protocol/freefall-protocol.v1.json`) as an [`Ink`].
//! - [`parse_draw_line`]: one draw line of the protocol's `x-draw` set
//!   (`src/freefall/draw.py`, sent in `computer.commands`) as an [`Ink`]:
//!   `box`, `highlight`, `circle`, `arrow`, `line`, `stroke`, `pen`, `marker`,
//!   `point` and `clear`, with `color=`, `width=`, `keep` and `@id`.
//!
//! Shapes are straight from the protocol: a ring around a point, a circle, an
//! arrow, a rectangle (outline or highlight), a line, and a pen/marker/stroke
//! polyline. Text, labels, cards, numbered steps, answer cards, element
//! (`#N`) placement and `erase` are not drawn yet: their lines and shapes are
//! refused (ignored) here.
//!
//! # Threading and ownership
//!
//! [`Drawing`], [`Ink`], [`Shape`], [`Mapping`], [`Mark`] and [`Color`] are
//! plain data: `Send`, `Sync`, `Clone`, no handles. A worker thread may parse
//! and build them (see [`Overlay::now`] for the clock they share).
//!
//! [`Overlay`] owns a layered Win32 window and its drawing surface. It is
//! **not** `Send`: create it, show, hide, apply and drop it on the UI thread
//! that runs the message loop (the same thread as the app's windows). Its
//! fade timer is a `WM_TIMER` on its own window, so the existing message loop
//! dispatches it without any other wiring. The overlay never activates, never
//! takes focus and never receives a click or a key: its extended styles are
//! `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE |
//! WS_EX_TOPMOST`, it is shown with `SW_SHOWNOACTIVATE`, and it answers
//! `WM_NCHITTEST` with `HTTRANSPARENT` and `WM_MOUSEACTIVATE` with
//! `MA_NOACTIVATE`.
//!
//! # Not wired into the app yet
//!
//! `ui.rs` and `session.rs` do not call this module: the app does not send
//! the `draw` capability and the runner does not surface `ink.draw` or draw
//! lines yet. When they do, the call is: parse the event or line, map it with
//! the frame's [`Mapping`] at `overlay.now()`, and `overlay.apply(&drawing)`
//! (and `overlay.clear()` when a task ends). If [`Overlay::new`] fails (no
//! window, no GDI+), the app keeps running and the reason is in the error.

use std::fmt;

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

// ------------------------------------------------------------------ overlay

/// The overlay window. Created hidden; lives on the UI thread (not `Send`).
#[cfg(windows)]
pub use imp::Overlay;

/// On other OSes the overlay window does not exist; the pure model above
/// still compiles and is tested.
#[cfg(not(windows))]
#[derive(Debug)]
pub struct Overlay;

#[cfg(not(windows))]
impl Overlay {
    pub fn new() -> Result<Overlay, String> {
        Err("the overlay window is implemented on Windows only".into())
    }
    pub fn show(&mut self) {}
    pub fn hide(&mut self) {}
    pub fn apply(&mut self, _drawing: &Drawing) {}
    pub fn clear(&mut self) {}
    pub fn is_visible(&self) -> bool {
        false
    }
    pub fn now(&self) -> f64 {
        0.0
    }
    pub fn last_error(&self) -> Option<&str> {
        None
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;
    use std::time::Instant;

    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
        SelectObject,
    };
    use windows::Win32::Graphics::GdiPlus::{
        CombineModeReplace, DashCapRound, FillModeWinding, GdipCreateBitmapFromScan0, GdipCreatePen1,
        GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePen, GdipDisposeImage, GdipDrawEllipse,
        GdipDrawLine, GdipDrawLines, GdipDrawRectangle, GdipFillEllipse, GdipFillPolygon, GdipFillRectangle,
        GdipGetImageGraphicsContext, GdipGraphicsClear, GdipSetClipRectI, GdipSetPenLineCap197819, GdipSetPenLineJoin,
        GdipSetPixelOffsetMode, GdipSetSmoothingMode, GdiplusShutdown, GdiplusStartup, GdiplusStartupInput, GpBitmap,
        GpBrush, GpGraphics, GpImage, GpPen, GpSolidFill, LineCapRound, LineJoinRound, PixelOffsetModeHighQuality,
        PointF, SmoothingModeAntiAlias, UnitPixel,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetSystemMetrics, GetWindowLongPtrW,
        HTTRANSPARENT, HWND_TOPMOST, KillTimer, MA_NOACTIVATE, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SetTimer,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_CLOSE, WM_DESTROY,
        WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    use super::{Drawing, Mark, POINT_RADIUS, Shape};

    const OVERLAY_CLASS: PCWSTR = w!("FreefallOverlay");
    const TIMER_ID: usize = 0xF0;
    /// `PixelFormat32bppPARGB` (gdipluspixelformats.h): premultiplied ARGB,
    /// the format `UpdateLayeredWindow` with `ULW_ALPHA` expects.
    const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;
    /// A virtual screen bigger than this (about 40 megapixels) is refused
    /// rather than allocating an enormous drawing surface.
    const MAX_PIXELS: i64 = 40_000_000;
    /// The highlight's fill is this fraction of its color's alpha.
    const HIGHLIGHT_FILL: f32 = 0.14;
    /// Fade redraws every 33 ms at most, and wakes at least once a second.
    const MIN_TIMER_MS: u32 = 33;
    const MAX_TIMER_MS: u32 = 1000;

    /// The overlay window and its state. The `Box` keeps the address the
    /// window's `GWLP_USERDATA` points at stable when the `Overlay` moves.
    pub struct Overlay {
        state: Box<State>,
    }

    struct State {
        hwnd: HWND,
        gdiplus: usize,
        screen_dc: HDC,
        origin: (i32, i32),
        size: (i32, i32),
        surface: Option<Surface>,
        drawing: Drawing,
        start: Instant,
        visible: bool,
        timer: bool,
        error: Option<String>,
    }

    impl Overlay {
        /// Creates the overlay window hidden: layered, click-through,
        /// no-activate, tool window, topmost, covering the virtual screen in
        /// physical pixels. Fails with a reason when Windows or GDI+ cannot
        /// provide it; the caller keeps running without an overlay.
        pub fn new() -> Result<Overlay, String> {
            // Per-monitor DPI aware, so physical pixels are not virtualized.
            // Best effort: this fails harmlessly if the app already set it.
            // SAFETY: a process-wide setting with no pointer arguments.
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            // SAFETY: every handle created here is released on the error
            // paths and by `Drop for Overlay` on success.
            unsafe {
                let instance =
                    GetModuleHandleW(None).map_err(|e| format!("overlay: no module handle: {}", e.message()))?;
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(overlay_proc),
                    hInstance: instance.into(),
                    lpszClassName: OVERLAY_CLASS,
                    ..Default::default()
                };
                // 0 when the class is already registered (a second overlay).
                RegisterClassW(&wc);

                let mut gdiplus = 0usize;
                let input = GdiplusStartupInput {
                    GdiplusVersion: 1,
                    DebugEventCallback: 0,
                    SuppressBackgroundThread: false.into(),
                    SuppressExternalCodecs: false.into(),
                };
                if GdiplusStartup(&mut gdiplus, &input, ptr::null_mut()).0 != 0 {
                    return Err("overlay: GDI+ did not start".into());
                }
                let screen_dc = GetDC(None);
                if screen_dc.0.is_null() {
                    GdiplusShutdown(gdiplus);
                    return Err("overlay: no screen device context".into());
                }
                let hwnd = match CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                    OVERLAY_CLASS,
                    w!("Freefall overlay"),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                ) {
                    Ok(hwnd) => hwnd,
                    Err(e) => {
                        ReleaseDC(None, screen_dc);
                        GdiplusShutdown(gdiplus);
                        return Err(format!("overlay: cannot create the window: {}", e.message()));
                    }
                };
                let state = Box::new(State {
                    hwnd,
                    gdiplus,
                    screen_dc,
                    origin: (0, 0),
                    size: (1, 1),
                    surface: None,
                    drawing: Drawing::new(),
                    start: Instant::now(),
                    visible: false,
                    timer: false,
                    error: None,
                });
                // SAFETY: `state` is boxed, so its address stays put when the
                // `Overlay` moves; `Drop for Overlay` clears this before the
                // box is freed.
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::addr_of!(*state) as isize);
                let mut overlay = Overlay { state };
                overlay.state.ensure_surface()?;
                Ok(overlay)
            }
        }

        /// Shows the overlay (without activating it) with its current drawing.
        pub fn show(&mut self) {
            let state = &mut *self.state;
            let now = state.now();
            match state.present(now) {
                Ok(()) => state.show_window(),
                Err(e) => state.error = Some(e),
            }
        }

        /// Hides the overlay. Its drawing is kept for the next `show`.
        pub fn hide(&mut self) {
            let state = &mut *self.state;
            state.hide_window();
        }

        /// Shows `drawing` on the overlay (replacing what was there) and makes
        /// the overlay visible when anything is left; hides it when `drawing`
        /// has no live marks. The marks' times are on [`Overlay::now`]'s clock.
        pub fn apply(&mut self, drawing: &Drawing) {
            let state = &mut *self.state;
            let now = state.now();
            state.drawing = drawing.clone();
            state.drawing.expire(now);
            if state.drawing.is_empty() {
                state.hide_window();
                return;
            }
            match state.present(now) {
                Ok(()) => state.show_window(),
                Err(e) => state.error = Some(e),
            }
        }

        /// Removes every drawing and hides the overlay (call it when a task
        /// ends or the user dismisses the drawings).
        pub fn clear(&mut self) {
            let state = &mut *self.state;
            state.drawing.clear();
            state.hide_window();
        }

        pub fn is_visible(&self) -> bool {
            self.state.visible
        }

        /// The clock [`Drawing`] marks use for this overlay: seconds since it
        /// was created.
        pub fn now(&self) -> f64 {
            self.state.start.elapsed().as_secs_f64()
        }

        /// The last presentation or drawing error, if any (the overlay fails
        /// soft: an error keeps the app running and leaves the window hidden
        /// or unchanged).
        pub fn last_error(&self) -> Option<&str> {
            self.state.error.as_deref()
        }

        /// The raw window handle, for tests and diagnostics.
        pub fn hwnd(&self) -> isize {
            self.state.hwnd.0 as isize
        }
    }

    impl Drop for Overlay {
        fn drop(&mut self) {
            let state = &mut *self.state;
            // SAFETY: the window's user data is cleared before the state is
            // freed, so no message dispatched meanwhile can reach it.
            unsafe {
                if !state.hwnd.0.is_null() {
                    let _ = KillTimer(Some(state.hwnd), TIMER_ID);
                    let _ = SetWindowLongPtrW(state.hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(state.hwnd);
                }
            }
            state.surface = None;
            // SAFETY: handles created in `Overlay::new` and owned here.
            unsafe {
                ReleaseDC(None, state.screen_dc);
                GdiplusShutdown(state.gdiplus);
            }
        }
    }

    struct Surface {
        mem_dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        bits: *mut u32,
        width: i32,
        height: i32,
    }

    impl Surface {
        /// A top-down 32-bit DIB section selected into a memory DC, filled by
        /// GDI+ and handed to `UpdateLayeredWindow`.
        unsafe fn new(screen_dc: HDC, width: i32, height: i32) -> Result<Surface, String> {
            // SAFETY: GDI handles are deleted on every error path and in Drop.
            unsafe {
                let mem_dc = CreateCompatibleDC(Some(screen_dc));
                if mem_dc.0.is_null() {
                    return Err("overlay: no memory device context".into());
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        // Negative: a top-down DIB, row 0 at the top of the screen.
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut raw: *mut c_void = ptr::null_mut();
                let bitmap = match CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut raw, None, 0) {
                    Ok(bitmap) if !raw.is_null() => bitmap,
                    Ok(bitmap) => {
                        let _ = DeleteObject(HGDIOBJ(bitmap.0));
                        let _ = DeleteDC(mem_dc);
                        return Err("overlay: the drawing surface has no pixels".into());
                    }
                    Err(e) => {
                        let _ = DeleteDC(mem_dc);
                        return Err(format!("overlay: cannot allocate the drawing surface: {}", e.message()));
                    }
                };
                let old = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
                Ok(Surface {
                    mem_dc,
                    bitmap,
                    old,
                    bits: raw as *mut u32,
                    width,
                    height,
                })
            }
        }
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            // SAFETY: these are the handles created in `Surface::new`.
            unsafe {
                let _ = SelectObject(self.mem_dc, self.old);
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }

    impl State {
        fn now(&self) -> f64 {
            self.start.elapsed().as_secs_f64()
        }

        /// Makes the drawing surface cover the virtual screen, reallocating
        /// it (and moving the window) when the screen layout changed.
        fn ensure_surface(&mut self) -> Result<(), String> {
            // SAFETY: plain system metrics and our own window.
            let (x, y, w, h) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > MAX_PIXELS {
                return Err(format!("overlay: unusable screen size {w}x{h}"));
            }
            let same_surface = self
                .surface
                .as_ref()
                .is_some_and(|s| s.width == w && s.height == h && self.origin == (x, y));
            if same_surface {
                return Ok(());
            }
            // SAFETY: `screen_dc` is a valid screen DC owned by `State`.
            let surface = unsafe { Surface::new(self.screen_dc, w, h) }?;
            self.surface = Some(surface);
            self.origin = (x, y);
            self.size = (w, h);
            // SAFETY: our own window; topmost, never activated.
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
            }
            Ok(())
        }

        fn show_window(&mut self) {
            // SAFETY: our own window; shown without activation and kept topmost.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    self.origin.0,
                    self.origin.1,
                    self.size.0,
                    self.size.1,
                    SWP_NOACTIVATE | SWP_NOSIZE,
                );
            }
            self.visible = true;
        }

        fn hide_window(&mut self) {
            self.stop_timer();
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }

        fn stop_timer(&mut self) {
            if self.timer {
                // SAFETY: the timer we set on our own window.
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_ID);
                }
                self.timer = false;
            }
        }

        /// Arms the fade timer when a mark will change on its own: soon
        /// (33 ms) during a fade, at most a second apart otherwise. Called
        /// from `present` (also right before the window is shown) and when
        /// the timer fires; hiding the window stops it.
        fn arm_timer(&mut self, now: f64) {
            let Some(next) = self.drawing.next_deadline(now) else {
                self.stop_timer();
                return;
            };
            let wait = ((next - now) * 1000.0).ceil().clamp(0.0, f64::from(MAX_TIMER_MS)) as u32;
            let ms = wait.clamp(MIN_TIMER_MS, MAX_TIMER_MS);
            // SAFETY: a timer on our own window, dispatched by the UI loop.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), TIMER_ID, ms, None);
            }
            self.timer = true;
        }

        /// Renders the drawing into the surface and presents it.
        fn present(&mut self, now: f64) -> Result<(), String> {
            self.ensure_surface()?;
            let Some(surface) = self.surface.as_ref() else {
                return Err("overlay: no drawing surface".into());
            };
            // SAFETY: the surface's pixels are valid for `width * height`
            // pixels while `surface` is borrowed; GDI+ writes into them.
            unsafe {
                render(surface, &self.drawing, self.origin, now)?;
            }
            self.update_layered()?;
            self.arm_timer(now);
            Ok(())
        }

        fn update_layered(&self) -> Result<(), String> {
            let Some(surface) = self.surface.as_ref() else {
                return Err("overlay: no drawing surface".into());
            };
            let dst = POINT {
                x: self.origin.0,
                y: self.origin.1,
            };
            let size = SIZE {
                cx: surface.width,
                cy: surface.height,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            // SAFETY: valid handles and descriptors for the call's duration.
            unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    Some(self.screen_dc),
                    Some(&dst),
                    Some(&size),
                    Some(surface.mem_dc),
                    Some(&src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .map_err(|e| format!("overlay: UpdateLayeredWindow failed: {}", e.message()))
            }
        }

        /// The timer tick: expires marks, animates fades, hides the window
        /// when nothing is left. Cheap no-op redraws are skipped until a fade
        /// starts.
        fn tick(&mut self) {
            if !self.visible {
                self.stop_timer();
                return;
            }
            let now = self.now();
            let removed = self.drawing.expire(now);
            if self.drawing.is_empty() {
                self.stop_timer();
                // SAFETY: our own window.
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
                return;
            }
            let fading = self.drawing.marks().iter().any(|m| m.opacity(now) < 1.0);
            if removed || fading {
                if let Err(e) = self.present(now) {
                    self.error = Some(e);
                    self.stop_timer();
                }
            } else {
                self.arm_timer(now);
            }
        }
    }

    /// The overlay's window procedure. It never takes focus or input, never
    /// closes, and never posts a quit: the app's loop owns the thread.
    unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_CLOSE | WM_DESTROY => LRESULT(0),
            WM_TIMER => {
                // SAFETY: the pointer is our boxed `State`, set for the
                // window's whole life and cleared before it is freed.
                unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
                    if !ptr.is_null() {
                        (*ptr).tick();
                    }
                }
                LRESULT(0)
            }
            _ => {
                // SAFETY: messages we do not handle go to the default proc.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    /// Clears the surface and draws every live mark into it with GDI+.
    unsafe fn render(surface: &Surface, drawing: &Drawing, origin: (i32, i32), now: f64) -> Result<(), String> {
        // SAFETY: `surface.bits` points at `width * height` u32 pixels for the
        // call; the GDI+ bitmap and graphics context are released below.
        unsafe {
            let mut bitmap: *mut GpBitmap = ptr::null_mut();
            let status = GdipCreateBitmapFromScan0(
                surface.width,
                surface.height,
                surface.width * 4,
                PIXEL_FORMAT_32BPP_PARGB,
                Some(surface.bits as *const u8),
                &mut bitmap,
            );
            if status.0 != 0 || bitmap.is_null() {
                return Err(format!("overlay: GDI+ bitmap failed ({})", status.0));
            }
            let mut graphics: *mut GpGraphics = ptr::null_mut();
            let status = GdipGetImageGraphicsContext(bitmap as *mut GpImage, &mut graphics);
            if status.0 != 0 || graphics.is_null() {
                let _ = GdipDisposeImage(bitmap as *mut GpImage);
                return Err(format!("overlay: GDI+ graphics failed ({})", status.0));
            }
            GdipGraphicsClear(graphics, 0);
            let _ = GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
            let _ = GdipSetPixelOffsetMode(graphics, PixelOffsetModeHighQuality);
            for mark in drawing.marks() {
                let opacity = mark.opacity(now);
                if opacity > 0.0 {
                    draw_mark(graphics, mark, opacity, origin);
                }
            }
            let _ = GdipDeleteGraphics(graphics);
            let _ = GdipDisposeImage(bitmap as *mut GpImage);
        }
        Ok(())
    }

    /// Draws one mark; coordinates are screen pixels, shifted by `origin` to
    /// surface pixels, inside the mark's clip rectangle.
    unsafe fn draw_mark(g: *mut GpGraphics, mark: &Mark, opacity: f32, origin: (i32, i32)) {
        // SAFETY: `g` is a live graphics context and every GDI+ object made
        // here is deleted before returning.
        unsafe {
            let ox = origin.0 as f32;
            let oy = origin.1 as f32;
            let [cx, cy, cw, ch] = mark.clip;
            let _ = GdipSetClipRectI(
                g,
                (cx - f64::from(ox)).floor() as i32,
                (cy - f64::from(oy)).floor() as i32,
                cw.ceil() as i32,
                ch.ceil() as i32,
                CombineModeReplace,
            );
            let argb = mark.color.argb(opacity);
            if argb >> 24 == 0 {
                return;
            }
            let width = (mark.width as f32).max(1.0);
            let x = |v: f64| v as f32 - ox;
            let y = |v: f64| v as f32 - oy;
            match &mark.shape {
                Shape::Point { x: px, y: py } => {
                    let (px, py) = (x(*px), y(*py));
                    let r = (POINT_RADIUS * mark.scale) as f32;
                    fill_ellipse(
                        g,
                        mark.color.argb(opacity * HIGHLIGHT_FILL),
                        px - r,
                        py - r,
                        2.0 * r,
                        2.0 * r,
                    );
                    stroke_ellipse(g, argb, width, px - r, py - r, 2.0 * r, 2.0 * r);
                    let dot = (r * 0.3).max(2.0);
                    fill_ellipse(g, argb, px - dot, py - dot, 2.0 * dot, 2.0 * dot);
                }
                Shape::Circle { x: px, y: py, r } => {
                    let r = *r as f32;
                    stroke_ellipse(g, argb, width, x(*px) - r, y(*py) - r, 2.0 * r, 2.0 * r);
                }
                Shape::Rect { x: px, y: py, w, h } => {
                    stroke_rect(g, argb, width, x(*px), y(*py), *w as f32, *h as f32);
                }
                Shape::Highlight { x: px, y: py, w, h } => {
                    let (px, py, w, h) = (x(*px), y(*py), *w as f32, *h as f32);
                    fill_rect(g, mark.color.argb(opacity * HIGHLIGHT_FILL), px, py, w, h);
                    stroke_rect(g, argb, width, px, py, w, h);
                }
                Shape::Line { x1, y1, x2, y2 } => {
                    stroke_line(g, argb, width, [x(*x1), y(*y1)], [x(*x2), y(*y2)]);
                }
                Shape::Arrow { x1, y1, x2, y2 } => {
                    draw_arrow(g, argb, width, [x(*x1), y(*y1)], [x(*x2), y(*y2)]);
                }
                Shape::Stroke { points } => {
                    let pts: Vec<PointF> = points.iter().map(|p| PointF { X: x(p[0]), Y: y(p[1]) }).collect();
                    if pts.len() >= 2 {
                        let mut pen: *mut GpPen = ptr::null_mut();
                        if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
                            let _ = GdipSetPenLineCap197819(pen, LineCapRound, LineCapRound, DashCapRound);
                            let _ = GdipSetPenLineJoin(pen, LineJoinRound);
                            let _ = GdipDrawLines(g, pen, pts.as_ptr(), pts.len() as i32);
                            let _ = GdipDeletePen(pen);
                        }
                    }
                }
            }
        }
    }

    unsafe fn stroke_line(g: *mut GpGraphics, argb: u32, width: f32, from: [f32; 2], to: [f32; 2]) {
        // SAFETY: `g` is live; the pen is deleted before returning.
        unsafe {
            let mut pen: *mut GpPen = ptr::null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
                let _ = GdipSetPenLineCap197819(pen, LineCapRound, LineCapRound, DashCapRound);
                let _ = GdipDrawLine(g, pen, from[0], from[1], to[0], to[1]);
                let _ = GdipDeletePen(pen);
            }
        }
    }

    unsafe fn stroke_ellipse(g: *mut GpGraphics, argb: u32, width: f32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the pen is deleted before returning.
        unsafe {
            let mut pen: *mut GpPen = ptr::null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
                let _ = GdipSetPenLineJoin(pen, LineJoinRound);
                let _ = GdipDrawEllipse(g, pen, x, y, w, h);
                let _ = GdipDeletePen(pen);
            }
        }
    }

    unsafe fn stroke_rect(g: *mut GpGraphics, argb: u32, width: f32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the pen is deleted before returning.
        unsafe {
            let mut pen: *mut GpPen = ptr::null_mut();
            if GdipCreatePen1(argb, width, UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
                let _ = GdipSetPenLineJoin(pen, LineJoinRound);
                let _ = GdipDrawRectangle(g, pen, x, y, w, h);
                let _ = GdipDeletePen(pen);
            }
        }
    }

    unsafe fn fill_ellipse(g: *mut GpGraphics, argb: u32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the brush is deleted before returning.
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(argb, &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillEllipse(g, brush as *mut GpBrush, x, y, w, h);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
        }
    }

    unsafe fn fill_rect(g: *mut GpGraphics, argb: u32, x: f32, y: f32, w: f32, h: f32) {
        // SAFETY: `g` is live; the brush is deleted before returning.
        unsafe {
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(argb, &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillRectangle(g, brush as *mut GpBrush, x, y, w, h);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
        }
    }

    /// A straight arrow from `from` to `to`: the shaft ends inside a filled
    /// head at the tip (the macOS overlay's proportions).
    unsafe fn draw_arrow(g: *mut GpGraphics, argb: u32, width: f32, from: [f32; 2], to: [f32; 2]) {
        let (dx, dy) = (to[0] - from[0], to[1] - from[1]);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1.0 {
            return;
        }
        let (ux, uy) = (dx / len, dy / len);
        let head = (width * 4.5).clamp(10.0, 36.0).min(len);
        let base = [to[0] - ux * head * 0.6, to[1] - uy * head * 0.6];
        // SAFETY: `g` is live; helpers clean up after themselves.
        unsafe {
            stroke_line(g, argb, width, from, base);
            let (sin, cos) = (std::f32::consts::PI / 7.0).sin_cos();
            let tri = [
                PointF { X: to[0], Y: to[1] },
                PointF {
                    X: to[0] - (ux * cos - uy * sin) * head,
                    Y: to[1] - (uy * cos + ux * sin) * head,
                },
                PointF {
                    X: to[0] - (ux * cos + uy * sin) * head,
                    Y: to[1] - (uy * cos - ux * sin) * head,
                },
            ];
            let mut brush: *mut GpSolidFill = ptr::null_mut();
            if GdipCreateSolidFill(argb, &mut brush).0 == 0 && !brush.is_null() {
                let _ = GdipFillPolygon(g, brush as *mut GpBrush, tri.as_ptr(), 3, FillModeWinding);
                let _ = GdipDeleteBrush(brush as *mut GpBrush);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::overlay::{Ink, Mapping, parse_draw_line, parse_ink};
        use windows::Win32::Foundation::{RECT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowRect, IsWindowVisible, SendMessageW};

        fn draw_test_mark(drawing: &mut Drawing, line: &str, map: &Mapping, now: f64) {
            let ink = parse_draw_line(line).unwrap();
            assert!(drawing.add(&ink, map, now), "{line}");
        }

        #[test]
        fn gdiplus_paints_premultiplied_pixels_into_the_dib() {
            // No window is created: a DIB section and GDI+ only.
            // SAFETY: handles are released at the end of the test.
            unsafe {
                let mut token = 0usize;
                let input = GdiplusStartupInput {
                    GdiplusVersion: 1,
                    DebugEventCallback: 0,
                    SuppressBackgroundThread: false.into(),
                    SuppressExternalCodecs: false.into(),
                };
                assert_eq!(GdiplusStartup(&mut token, &input, ptr::null_mut()).0, 0);
                let screen = GetDC(None);
                assert!(!screen.0.is_null());
                let surface = Surface::new(screen, 64, 64).unwrap();
                let mut drawing = Drawing::new();
                let map = Mapping {
                    region: [0.0, 0.0, 64.0, 64.0],
                    frame: [64, 64],
                };
                let ink = parse_draw_line("box 8 8 32 24 color=#ff0000 keep").unwrap();
                assert!(drawing.add(&ink, &map, 0.0));
                render(&surface, &drawing, (0, 0), 0.0).unwrap();
                let at = |x: usize, y: usize| *surface.bits.add(y * 64 + x);
                // The middle of the top border: opaque, premultiplied red.
                let p = at(10, 8);
                let (a, r, g, b) = ((p >> 24) & 0xff, (p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
                assert!(a >= 0xf0 && r >= 0xf0 && g <= 0x10 && b <= 0x10, "pixel {p:#010x}");
                // Premultiplied: color channels never exceed alpha.
                assert!(r <= a && g <= a && b <= a);
                assert_eq!(at(20, 20), 0, "a box is an outline: its middle is transparent");
                assert_eq!(at(60, 60), 0, "outside the mark the surface is transparent");
                drop(surface);
                ReleaseDC(None, screen);
                GdiplusShutdown(token);
            }
        }

        #[test]
        #[ignore = "creates a real layered window for a moment; run with --ignored on a desktop"]
        fn smoke_overlay_shows_and_hides() {
            let mut overlay = Overlay::new().unwrap();
            assert!(!overlay.is_visible());
            let hwnd = HWND(overlay.hwnd() as *mut c_void);
            // SAFETY: queries on our own window.
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                let want = (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST).0;
                assert_eq!(ex & want, want, "extended styles {ex:#x}");
                assert!(!IsWindowVisible(hwnd).as_bool(), "created hidden");
                let hit = SendMessageW(hwnd, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0))).0;
                assert_eq!(hit, HTTRANSPARENT as isize, "clicks pass through");
            }
            // A small drawing in the top-left corner of the primary screen.
            let map = Mapping {
                region: [8.0, 8.0, 160.0, 120.0],
                frame: [160, 120],
            };
            let now = overlay.now();
            let mut drawing = Drawing::new();
            let ink = parse_ink(
                r##"{"type":"ink.draw","data":{"shape":"rect","params":{"x":10,"y":10,"w":60,"h":40},"color":"#4285ff","ttl_ms":1200}}"##,
            )
            .unwrap();
            assert!(drawing.add(&ink, &map, now));
            draw_test_mark(&mut drawing, "point 120 30 keep", &map, now);
            draw_test_mark(&mut drawing, "circle 40 70 20 color=green keep", &map, now);
            draw_test_mark(&mut drawing, "arrow 10 100 80 90 width=4 color=red keep", &map, now);
            draw_test_mark(&mut drawing, "highlight 90 60 50 30 color=yellow keep", &map, now);
            draw_test_mark(&mut drawing, "pen 100 100 10 0 0 -10 20 0 keep", &map, now);
            overlay.apply(&drawing);
            assert!(overlay.is_visible(), "{:?}", overlay.last_error());
            assert!(overlay.last_error().is_none(), "{:?}", overlay.last_error());
            // SAFETY: queries on our own window; the smoke run pauses briefly
            // so the drawing is actually presented before it is cleared.
            unsafe {
                assert!(IsWindowVisible(hwnd).as_bool());
                let mut rect = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rect);
                assert!(rect.right - rect.left >= 160 && rect.bottom - rect.top >= 120);
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
            overlay.clear();
            assert!(!overlay.is_visible());
            // SAFETY: query on our own window.
            unsafe {
                assert!(!IsWindowVisible(hwnd).as_bool());
            }
            drop(overlay);
        }

        #[test]
        #[ignore = "creates a real layered window for a moment; run with --ignored on a desktop"]
        fn smoke_overlay_ttl_expires_on_its_own() {
            let mut overlay = Overlay::new().unwrap();
            let map = Mapping {
                region: [8.0, 8.0, 64.0, 64.0],
                frame: [64, 64],
            };
            let now = overlay.now();
            let mut drawing = Drawing::new();
            let ink: Ink = parse_ink(
                r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":32,"y":32,"r":16},"ttl_ms":400}}"#,
            )
            .unwrap();
            assert!(drawing.add(&ink, &map, now));
            overlay.apply(&drawing);
            assert!(overlay.is_visible());
            // Pump the thread's messages so the overlay's fade timer ticks.
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
            };
            let deadline = Instant::now() + std::time::Duration::from_secs(3);
            while overlay.is_visible() && Instant::now() < deadline {
                // SAFETY: pumping only this thread's own messages.
                unsafe {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(!overlay.is_visible(), "the drawing expired and hid the overlay");
            assert!(overlay.last_error().is_none(), "{:?}", overlay.last_error());
        }
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn map(region: [f64; 4], frame: [u32; 2]) -> Mapping {
        Mapping { region, frame }
    }

    fn base() -> Mapping {
        map([100.0, 50.0, 640.0, 400.0], [1280, 800])
    }

    fn draw_shape(shape: Shape) -> Ink {
        Ink::Draw(Draw {
            shape,
            color: GUIDE_COLOR,
            ttl_ms: None,
            keep: false,
            id: None,
            width: None,
        })
    }

    fn only_shape(drawing: &Drawing) -> &Shape {
        assert_eq!(drawing.len(), 1);
        &drawing.marks()[0].shape
    }

    #[test]
    fn pure_model_is_plain_data() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Drawing>();
        send_sync::<Ink>();
        send_sync::<Shape>();
        send_sync::<Mapping>();
        send_sync::<Mark>();
        send_sync::<Color>();
    }

    #[test]
    fn colors_parse_names_and_hex() {
        assert_eq!(Color::parse("#4285ff"), Some(GUIDE_COLOR));
        assert_eq!(Color::parse("red"), Some(Color::new(0xff, 0x3b, 0x30, 0xff)));
        assert_eq!(Color::parse("Blue"), Some(Color::new(0x00, 0x7a, 0xff, 0xff)));
        assert_eq!(Color::parse("#4285ff80"), Some(Color::new(0x42, 0x85, 0xff, 0x80)));
        assert_eq!(GUIDE_COLOR.argb(1.0), 0xff42_85ff);
        assert_eq!(Color::new(10, 20, 30, 200).argb(0.5), 0x640a_141e);
        assert_eq!(Color::new(10, 20, 30, 0).argb(1.0) >> 24, 0);
        for bad in ["#12345", "#1234567", "#gggggg", "#4285ff10", "mauve", ""] {
            assert_eq!(Color::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn maps_frame_pixels_to_screen_physical_pixels() {
        let m = base(); // half-size frame: scale 0.5 on both axes
        assert_eq!(m.bounds(), Some([100.0, 50.0, 640.0, 400.0]));
        assert_eq!(m.scale(), Some([0.5, 0.5]));
        assert_eq!(m.to_screen(0.0, 0.0), Some([100.0, 50.0]));
        assert_eq!(m.to_screen(1279.0, 799.0), Some([739.5, 449.5]));
        assert_eq!(m.to_screen(1280.0, 800.0), Some([740.0, 450.0]));
        // An empty or non-finite mapping maps nothing.
        for bad in [
            map([0.0, 0.0, 100.0, 100.0], [0, 10]),
            map([0.0, 0.0, 0.0, 100.0], [10, 10]),
            map([f64::NAN, 0.0, 100.0, 100.0], [10, 10]),
        ] {
            assert_eq!(bad.bounds(), None);
            assert_eq!(bad.to_screen(1.0, 1.0), None);
        }
        assert_eq!(m.to_screen(f64::NAN, 0.0), None);

        let mut drawing = Drawing::new();
        assert!(drawing.add(
            &draw_shape(Shape::Rect {
                x: 100.0,
                y: 50.0,
                w: 200.0,
                h: 100.0
            }),
            &m,
            1.0
        ));
        let mark = &drawing.marks()[0];
        assert_eq!(
            mark.shape,
            Shape::Rect {
                x: 150.0,
                y: 75.0,
                w: 100.0,
                h: 50.0
            }
        );
        assert_eq!(mark.clip, [100.0, 50.0, 640.0, 400.0]);
        assert_eq!(mark.width, 2.5 * 0.5, "points scale with the frame mapping");
        assert_eq!((mark.born, mark.expires, mark.fade), (1.0, Some(7.0), FADE_S));

        let mut drawing = Drawing::new();
        assert!(drawing.add(
            &draw_shape(Shape::Circle {
                x: 640.0,
                y: 400.0,
                r: 40.0
            }),
            &m,
            0.0
        ));
        assert_eq!(
            *only_shape(&drawing),
            Shape::Circle {
                x: 420.0,
                y: 250.0,
                r: 20.0
            }
        );

        // A multi-monitor desktop may have a negative origin; the region is
        // pixels, not points, so the mapping is the same.
        let left = map([-1920.0, 0.0, 1920.0, 1080.0], [1920, 1080]);
        assert_eq!(left.to_screen(10.0, 20.0), Some([-1910.0, 20.0]));
        let mut drawing = Drawing::new();
        assert!(drawing.add(&draw_shape(Shape::Point { x: 100.0, y: 200.0 }), &left, 0.0));
        assert_eq!(*only_shape(&drawing), Shape::Point { x: -1820.0, y: 200.0 });
        assert_eq!(drawing.marks()[0].clip, [-1920.0, 0.0, 1920.0, 1080.0]);

        // An invalid mapping ignores every shape and never panics.
        let mut drawing = Drawing::new();
        assert!(!drawing.add(
            &draw_shape(Shape::Circle { x: 1.0, y: 1.0, r: 5.0 }),
            &map([0.0; 4], [0, 0]),
            0.0
        ));
        assert!(drawing.is_empty());
    }

    #[test]
    fn clips_shapes_to_the_frame_bounds() {
        let m = map([0.0, 0.0, 200.0, 100.0], [200, 100]); // 1:1: region == bounds
        let add = |shape: Shape| {
            let mut d = Drawing::new();
            let added = d.add(&draw_shape(shape), &m, 0.0);
            (added, d)
        };

        // Rectangles are intersected with the bounds; those fully outside go.
        let (added, d) = add(Shape::Rect {
            x: -20.0,
            y: 10.0,
            w: 50.0,
            h: 200.0,
        });
        assert!(added);
        assert_eq!(
            *only_shape(&d),
            Shape::Rect {
                x: 0.0,
                y: 10.0,
                w: 30.0,
                h: 90.0
            }
        );
        assert!(
            !add(Shape::Rect {
                x: 250.0,
                y: 10.0,
                w: 10.0,
                h: 10.0
            })
            .0
        );
        assert!(
            !add(Shape::Rect {
                x: 200.0,
                y: 0.0,
                w: 10.0,
                h: 10.0
            })
            .0,
            "touching the edge is no area"
        );
        let (added, d) = add(Shape::Highlight {
            x: 150.0,
            y: -10.0,
            w: 100.0,
            h: 30.0,
        });
        assert!(added);
        assert_eq!(
            *only_shape(&d),
            Shape::Highlight {
                x: 150.0,
                y: 0.0,
                w: 50.0,
                h: 20.0
            }
        );
        assert!(
            !add(Shape::Highlight {
                x: -50.0,
                y: 120.0,
                w: 10.0,
                h: 10.0
            })
            .0
        );

        // Segments are clipped (Liang-Barsky); arrows keep their direction.
        let (added, d) = add(Shape::Line {
            x1: -50.0,
            y1: 50.0,
            x2: 50.0,
            y2: 50.0,
        });
        assert!(added);
        assert_eq!(
            *only_shape(&d),
            Shape::Line {
                x1: 0.0,
                y1: 50.0,
                x2: 50.0,
                y2: 50.0
            }
        );
        let (added, d) = add(Shape::Arrow {
            x1: 100.0,
            y1: -20.0,
            x2: 100.0,
            y2: 150.0,
        });
        assert!(added);
        assert_eq!(
            *only_shape(&d),
            Shape::Arrow {
                x1: 100.0,
                y1: 0.0,
                x2: 100.0,
                y2: 100.0
            }
        );
        assert!(
            !add(Shape::Line {
                x1: 300.0,
                y1: 0.0,
                x2: 400.0,
                y2: 10.0
            })
            .0
        );
        assert!(
            !add(Shape::Arrow {
                x1: -10.0,
                y1: -10.0,
                x2: -1.0,
                y2: -2.0
            })
            .0
        );

        // Points and circles are dropped when they miss the bounds; a circle
        // that reaches in is kept and clipped by its clip rectangle.
        assert!(add(Shape::Point { x: 10.0, y: 10.0 }).0);
        assert!(!add(Shape::Point { x: 201.0, y: 10.0 }).0);
        assert!(!add(Shape::Point { x: -1.0, y: 10.0 }).0);
        let (added, d) = add(Shape::Circle {
            x: 150.0,
            y: 50.0,
            r: 100.0,
        });
        assert!(added);
        assert_eq!(
            *only_shape(&d),
            Shape::Circle {
                x: 150.0,
                y: 50.0,
                r: 100.0
            }
        );
        assert_eq!(d.marks()[0].clip, [0.0, 0.0, 200.0, 100.0]);
        assert!(
            !add(Shape::Circle {
                x: 500.0,
                y: 500.0,
                r: 5.0
            })
            .0
        );

        // Polylines: the visible parts stay, joined where they share a point.
        let (added, d) = add(Shape::Stroke {
            points: vec![[-10.0, 50.0], [100.0, 50.0], [250.0, 50.0]],
        });
        assert!(added);
        assert_eq!(
            *only_shape(&d),
            Shape::Stroke {
                points: vec![[0.0, 50.0], [100.0, 50.0], [200.0, 50.0]]
            }
        );
        assert!(
            !add(Shape::Stroke {
                points: vec![[-10.0, -10.0], [300.0, -5.0], [250.0, 150.0]],
            })
            .0
        );
    }

    #[test]
    fn marks_fade_and_expire() {
        let m = base();
        let mut d = Drawing::new();
        // A ttl_ms circle, added at t = 10 s: gone at 11.2 s, fading from 10.4 s.
        let ink = parse_ink(
            r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":640,"y":400,"r":40},"ttl_ms":1200}}"#,
        )
        .unwrap();
        assert!(d.add(&ink, &m, 10.0));
        let mark = &d.marks()[0];
        assert_eq!(mark.expires, Some(11.2));
        assert_eq!(mark.opacity(10.0), 1.0);
        assert_eq!(mark.opacity(10.4), 1.0, "not fading yet");
        assert!((mark.opacity(10.8) - 0.5).abs() < 1e-6, "half way through the fade");
        assert!(mark.opacity(11.199) < 0.01);
        assert_eq!(mark.opacity(11.2), 0.0);
        assert!(mark.expired(11.2) && !mark.expired(11.19));
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(
            d.next_deadline(10.0).is_some_and(|t| close(t, 10.4)),
            "{:?}",
            d.next_deadline(10.0)
        );
        assert!(d.next_deadline(10.6).is_some_and(|t| close(t, 11.2)));
        assert!(!d.expire(11.19));
        assert!(d.expire(11.3));
        assert!(d.is_empty());
        assert_eq!(d.next_deadline(11.3), None);

        // No ttl_ms: the default 6 s. ttl_ms 0 never shows.
        let mut d = Drawing::new();
        let plain = parse_ink(r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":1,"y":1,"r":5}}}"#).unwrap();
        assert!(d.add(&plain, &m, 2.0));
        assert_eq!(d.marks()[0].expires, Some(2.0 + DEFAULT_TTL_S));
        let zero =
            parse_ink(r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":1,"y":1,"r":5},"ttl_ms":0}}"#)
                .unwrap();
        assert!(!d.add(&zero, &m, 3.0));
        assert_eq!(d.len(), 1);

        // keep: stays until cleared, no deadline.
        let mut d = Drawing::new();
        assert!(d.add(&parse_draw_line("circle 10 10 5 keep").unwrap(), &m, 0.0));
        assert_eq!(d.marks()[0].expires, None);
        assert_eq!(d.marks()[0].opacity(1e9), 1.0);
        assert!(!d.expire(1e9));
        assert_eq!(d.next_deadline(0.0), None);
    }

    #[test]
    fn clear_replaces_ids_and_caps_the_count() {
        let m = map([0.0, 0.0, 200.0, 200.0], [200, 200]);
        let mut d = Drawing::new();
        assert!(!d.add(&Ink::Clear, &m, 0.0), "clearing nothing is no change");
        assert!(d.add(&parse_draw_line("box 10 10 20 20 @a").unwrap(), &m, 0.0));
        assert!(d.add(&parse_draw_line("circle 50 50 10").unwrap(), &m, 0.0));
        // The same @id replaces the earlier drawing in place of a duplicate.
        let before = d.len();
        assert!(d.add(&parse_draw_line("box 30 30 20 20 @a color=red").unwrap(), &m, 0.0));
        assert_eq!(d.len(), before);
        assert_eq!(d.marks().iter().filter(|m| m.id.as_deref() == Some("a")).count(), 1);
        assert_eq!(
            d.marks().iter().find(|m| m.id.is_some()).unwrap().color,
            Color::parse("red").unwrap()
        );

        // At most MAX_MARKS on screen: the oldest goes first.
        let mut d = Drawing::new();
        for i in 0..(MAX_MARKS + 5) {
            let line = format!("circle {} 10 2", i + 1);
            assert!(d.add(&parse_draw_line(&line).unwrap(), &m, 0.0));
        }
        assert_eq!(d.len(), MAX_MARKS);
        let first = &d.marks()[0];
        assert_eq!(
            first.shape,
            Shape::Circle {
                x: 6.0,
                y: 10.0,
                r: 2.0
            },
            "the first five were dropped"
        );

        // clear removes everything once.
        assert!(d.add(&Ink::Clear, &m, 0.0));
        assert!(d.is_empty());
        assert!(!d.clear());
        assert!(!d.add(&Ink::Clear, &m, 0.0));
    }

    #[test]
    fn ignores_malformed_and_out_of_frame_shapes() {
        let m = base();
        let mut d = Drawing::new();
        let bad_ink = [
            "",
            "not json",
            r#"{"type":"say","data":{"text":"hi"}}"#,
            r#"{"type":"ink.draw"}"#,
            r#"{"type":"ink.draw","data":{"shape":"wiggle","params":{}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"text","params":{"x":1,"y":1,"text":"hi"}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":1,"y":1}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":1,"y":1,"r":0}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":1,"y":1,"r":"big"}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"rect","params":{"x":1,"y":1,"w":-5,"h":4}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"arrow","params":{"x1":5,"y1":5,"x2":5,"y2":5}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"line","params":{"x1":5,"y1":5}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"pen","params":{"x":1,"y":1,"moves":[[0,0]]}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"stroke","params":{"pts":[[1,1],[1,1]]}}}"#,
            r#"{"type":"ink.draw","data":{"shape":"clear","color":"mauve"}}"#,
            r#"{"type":"ink.draw","data":{"shape":"clear","ttl_ms":-5}}"#,
            r#"{"type":"ink.draw","data":{"shape":"rect","params":[1,2,3,4]}}"#,
        ];
        for text in bad_ink {
            assert!(parse_ink(text).is_err(), "{text}");
        }
        let bad_lines = [
            "",
            "wiggle 1 2",
            "circle 1 2",
            "circle 1 2 0",
            "box 1 2 0 4",
            "box 1 2 4",
            "highlight 1 2 4 4 5",
            "arrow 1 1 1 1",
            "line 1 2 3",
            "stroke 1 2",
            "stroke 1 1 1 1",
            "pen 1 1",
            "pen 1 1 0 0",
            "pen 1 1 2",
            "marker 1 1 2 2 speed=warp",
            "clear 1",
            "box 1 2 3 4 @bad!",
            "box 1 2 3 4 id=",
            "box 1 2 3 4 color=#ff000010",
            "box 1 2 3 4 color=chartreuse",
            "circle 1 2 3 width=0",
            "circle 1 2 3 width=25",
            "circle 1 2 3 \"label",
            "stroke 1 1 2 2 \"label\"",
            "card 1 2 \"hello\"",
            "step 1 10 10",
            "erase @a",
            "answer 10 10 \"hello\"",
            "circle #3",
            "box 1 2 3 4 icon=star.fill",
        ];
        for line in bad_lines {
            assert!(parse_draw_line(line).is_err(), "{line}");
        }
        // Whole shapes outside the frame are ignored as well.
        assert!(!d.add(
            &draw_shape(Shape::Rect {
                x: 5000.0,
                y: 5000.0,
                w: 10.0,
                h: 10.0
            }),
            &m,
            0.0
        ));
        assert!(!d.add(&parse_draw_line("circle 99999 99999 5").unwrap(), &m, 0.0));
        assert!(!d.add(
            &draw_shape(Shape::Circle {
                x: f64::NAN,
                y: 1.0,
                r: 5.0
            }),
            &m,
            0.0
        ));
        assert!(!d.add(
            &draw_shape(Shape::Line {
                x1: 1.0,
                y1: 1.0,
                x2: 1.0,
                y2: 1.0
            }),
            &m,
            0.0
        ));
        assert!(d.is_empty());
    }

    #[test]
    fn parses_ink_draw_events() {
        let guide = GUIDE_COLOR;
        // The protocol's own example.
        let ink = parse_ink(
            r##"{"type":"ink.draw","id":"e1","data":{"shape":"rect","params":{"x":10,"y":10,"w":40,"h":20},"color":"#4285ff","ttl_ms":1200}}"##,
        )
        .unwrap();
        assert_eq!(
            ink,
            Ink::Draw(Draw {
                shape: Shape::Rect {
                    x: 10.0,
                    y: 10.0,
                    w: 40.0,
                    h: 20.0
                },
                color: guide,
                ttl_ms: Some(1200),
                keep: false,
                id: None,
                width: None,
            })
        );
        // The inspect event the brain sends (dispatch.py) has an implicit color.
        let ink = parse_ink(
            r#"{"type":"ink.draw","data":{"shape":"rect","params":{"x":4,"y":10,"w":80,"h":16},"ttl_ms":1200}}"#,
        )
        .unwrap();
        assert!(matches!(
            ink,
            Ink::Draw(Draw { shape: Shape::Rect { .. }, color, .. }) if color == guide
        ));
        // The live companion's locate: a circle as a bounding box (live/agent.py).
        let ink = parse_ink(
            r##"{"type":"ink.draw","data":{"shape":"circle","params":{"x":86,"y":86,"w":28,"h":28},"color":"#4285ff","ttl_ms":900}}"##,
        )
        .unwrap();
        assert_eq!(
            ink,
            Ink::Draw(Draw {
                shape: Shape::Circle {
                    x: 100.0,
                    y: 100.0,
                    r: 14.0
                },
                color: guide,
                ttl_ms: Some(900),
                keep: false,
                id: None,
                width: None,
            })
        );
        let cases = [
            (
                r#"{"type":"ink.draw","data":{"shape":"circle","params":{"x":40,"y":18,"r":12}}}"#,
                Shape::Circle {
                    x: 40.0,
                    y: 18.0,
                    r: 12.0,
                },
            ),
            (
                r#"{"type":"ink.draw","data":{"shape":"highlight","params":{"x":4,"y":10,"w":80,"h":16},"color":"yellow"}}"#,
                Shape::Highlight {
                    x: 4.0,
                    y: 10.0,
                    w: 80.0,
                    h: 16.0,
                },
            ),
            (
                r#"{"type":"ink.draw","data":{"shape":"arrow","params":{"x1":10,"y1":80,"x2":40,"y2":18}}}"#,
                Shape::Arrow {
                    x1: 10.0,
                    y1: 80.0,
                    x2: 40.0,
                    y2: 18.0,
                },
            ),
            (
                r#"{"type":"ink.draw","data":{"shape":"line","params":{"x1":1,"y1":2,"x2":3,"y2":4}}}"#,
                Shape::Line {
                    x1: 1.0,
                    y1: 2.0,
                    x2: 3.0,
                    y2: 4.0,
                },
            ),
            (
                r#"{"type":"ink.draw","data":{"shape":"point","params":{"x":7,"y":8}}}"#,
                Shape::Point { x: 7.0, y: 8.0 },
            ),
            (
                r#"{"type":"ink.draw","data":{"shape":"pen","params":{"x":10,"y":10,"moves":[[5,0],[0,5],[-5,0]]}}}"#,
                Shape::Stroke {
                    points: vec![[10.0, 10.0], [15.0, 10.0], [15.0, 15.0], [10.0, 15.0]],
                },
            ),
            (
                r#"{"type":"ink.draw","data":{"shape":"stroke","params":{"pts":[[1,1],[5,5],[9,1]]}}}"#,
                Shape::Stroke {
                    points: vec![[1.0, 1.0], [5.0, 5.0], [9.0, 1.0]],
                },
            ),
        ];
        for (text, shape) in cases {
            match parse_ink(text).unwrap() {
                Ink::Draw(d) => assert_eq!(d.shape, shape, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        assert_eq!(
            parse_ink(r#"{"type":"ink.draw","data":{"shape":"clear","params":{}}}"#).unwrap(),
            Ink::Clear
        );
    }

    #[test]
    fn parses_draw_lines() {
        let color = |name: &str| Color::parse(name).unwrap();
        let parsed = |line: &str| match parse_draw_line(line).unwrap() {
            Ink::Draw(d) => d,
            other => panic!("{line}: {other:?}"),
        };
        let box_line = parsed("box 10 20 30 40");
        assert_eq!(
            box_line.shape,
            Shape::Rect {
                x: 10.0,
                y: 20.0,
                w: 30.0,
                h: 40.0
            }
        );
        assert_eq!(
            (box_line.color, box_line.keep, box_line.id.clone(), box_line.ttl_ms),
            (GUIDE_COLOR, false, None, None)
        );

        let hl = parsed(r#"highlight 4 10 80 16 "the button" color=#ffcc00 keep @h1 width=6"#);
        assert_eq!(
            hl.shape,
            Shape::Highlight {
                x: 4.0,
                y: 10.0,
                w: 80.0,
                h: 16.0
            }
        );
        assert_eq!(hl.color, Color::new(0xff, 0xcc, 0x00, 0xff));
        assert!(hl.keep);
        assert_eq!(hl.id.as_deref(), Some("h1"));
        assert_eq!(hl.width, Some(6.0));

        assert_eq!(
            parsed("circle 40 18 12 red").shape,
            Shape::Circle {
                x: 40.0,
                y: 18.0,
                r: 12.0
            }
        );
        assert_eq!(parsed("circle 40 18 12 red").color, color("red"));
        let arrow = parsed("arrow,10,80,40,18 straight width=5 color=blue");
        assert_eq!(
            arrow.shape,
            Shape::Arrow {
                x1: 10.0,
                y1: 80.0,
                x2: 40.0,
                y2: 18.0
            }
        );
        assert_eq!(arrow.width, Some(5.0));
        assert_eq!(
            parsed("line 1 2 3 4").shape,
            Shape::Line {
                x1: 1.0,
                y1: 2.0,
                x2: 3.0,
                y2: 4.0
            }
        );
        assert_eq!(
            parsed("stroke 1 1 5 5 9 1").shape,
            Shape::Stroke {
                points: vec![[1.0, 1.0], [5.0, 5.0], [9.0, 1.0]]
            }
        );
        let pen = parsed("pen 10 10 5 0 0 5 -5 0 speed=fast");
        assert_eq!(
            pen.shape,
            Shape::Stroke {
                points: vec![[10.0, 10.0], [15.0, 10.0], [15.0, 15.0], [10.0, 15.0]]
            }
        );
        assert_eq!(pen.width, None);
        let marker = parsed("marker 1 1 20 0 0 10");
        assert_eq!(marker.width, Some(14.0), "a marker is a wide highlighter");
        assert_eq!(
            marker.shape,
            Shape::Stroke {
                points: vec![[1.0, 1.0], [21.0, 1.0], [21.0, 11.0]]
            }
        );
        assert_eq!(
            parsed(r#"point 50 60 "click the Save button""#).shape,
            Shape::Point { x: 50.0, y: 60.0 }
        );
        assert_eq!(
            parsed("rectangle 1 2 3 4").shape,
            Shape::Rect {
                x: 1.0,
                y: 2.0,
                w: 3.0,
                h: 4.0
            }
        );
        assert_eq!(parse_draw_line("clear").unwrap(), Ink::Clear);
        assert_eq!(parse_draw_line("  CLEAR ").unwrap(), Ink::Clear);
    }

    #[test]
    fn parsed_ink_lands_on_the_mapped_screen_with_its_lifetime() {
        let m = base();
        let mut d = Drawing::new();
        // A pen line in frame pixels maps to screen pixels and stays 6 s.
        let ink = parse_draw_line("pen 100 100 400 0 0 200 color=green").unwrap();
        assert!(d.add(&ink, &m, 50.0));
        assert_eq!(
            *only_shape(&d),
            Shape::Stroke {
                points: vec![[150.0, 100.0], [350.0, 100.0], [350.0, 200.0]]
            }
        );
        assert_eq!(d.marks()[0].expires, Some(50.0 + DEFAULT_TTL_S));
        // A bad mapping ignores even a valid shape.
        let mut d = Drawing::new();
        let bad = Mapping {
            region: [0.0, 0.0, -1.0, 10.0],
            frame: [10, 10],
        };
        assert!(!d.add(&ink, &bad, 0.0));
    }
}
