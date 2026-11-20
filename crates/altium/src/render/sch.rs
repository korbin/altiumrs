//! Schematic component / document renderer.
//!
//! Everything is drawn in sheet units (10 mil) scaled by the transform, so text, line widths
//! and symbol glyphs keep their proportions at any output size. Text uses the sheet's font
//! table: an Altium font size is a cell height (ascent + descent) in sheet units.

#![allow(clippy::too_many_arguments)]

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use super::context::{FontFace, RenderContext, RenderOptions, TextAnchorH, TextAnchorV};
use super::svg::SvgContext;
use super::transform::CoordTransform;
use super::{overline, text};
use crate::color::Color;
use crate::coord::{Coord, CoordPoint, CoordRect};
use crate::enums::{PinElectricalType, PinOrientation, PowerPortStyle, TextJustification};
use crate::sch::binary::line_width_to_index;
use crate::sch::document::SheetInfo;
use crate::sch::primitives::{
    Arc, Bezier, Blanket, Bus, BusEntry, Ellipse, EllipticalArc, HarnessConnector, Image, Junction,
    Label, Line, NetLabel, NoErc, Parameter, ParameterSet, Pie, Pin, Polygon, Polyline, Port,
    PowerObject, PrimitiveCommon, Rectangle, RoundedRectangle, SheetEntry, SheetSymbol,
    SignalHarness, TextFrame, Wire,
};
use crate::sch::{Component, Document};

/// Raw coordinate units per sheet unit (10 mil).
const UNIT: f64 = 100_000.0;

/// Thinnest stroke drawn, in pixels ("Smallest" lines are hairlines).
const MIN_STROKE: f64 = 1.0;

/// Colour Altium draws auto-placed (unlocked) junctions in.
const NAVY: Color = Color::rgb(0x00, 0x00, 0x80);

/// Default harness colours (fill, border) when neither the port nor a connector sets one.
const HARNESS_FILL: Color = Color::rgb(0xED, 0xF3, 0xFB);
const HARNESS_BORDER: Color = Color::rgb(0x8F, 0x9F, 0xC9);

/// Pin numbers sit with their baseline this far above the pin line (sheet units).
const PIN_NUMBER_LIFT: f64 = 1.5;

/// Altium colour (BGR). A colour key Altium leaves out reads as 0, which is black.
fn bgr(c: i32) -> Color {
    Color::from_altium_bgr(c)
}

fn with_alpha(c: Color, a: u8) -> Color {
    Color::rgba(c.r, c.g, c.b, a)
}

fn justification_anchors(j: TextJustification) -> (TextAnchorH, TextAnchorV) {
    use TextJustification as J;
    match j {
        J::BottomLeft => (TextAnchorH::Left, TextAnchorV::Bottom),
        J::BottomCenter => (TextAnchorH::Center, TextAnchorV::Bottom),
        J::BottomRight => (TextAnchorH::Right, TextAnchorV::Bottom),
        J::MiddleLeft => (TextAnchorH::Left, TextAnchorV::Middle),
        J::MiddleCenter => (TextAnchorH::Center, TextAnchorV::Middle),
        J::MiddleRight => (TextAnchorH::Right, TextAnchorV::Middle),
        J::TopLeft => (TextAnchorH::Left, TextAnchorV::Top),
        J::TopCenter => (TextAnchorH::Center, TextAnchorV::Top),
        J::TopRight => (TextAnchorH::Right, TextAnchorV::Top),
    }
}

fn flip_h(h: TextAnchorH) -> TextAnchorH {
    match h {
        TextAnchorH::Left => TextAnchorH::Right,
        TextAnchorH::Right => TextAnchorH::Left,
        TextAnchorH::Center => TextAnchorH::Center,
    }
}

// Sheet style: font table and document-wide context

/// One entry of a schematic font table.
#[derive(Debug, Clone, PartialEq)]
pub struct SchFont {
    pub family: String,
    /// Cell height (ascent + descent) in sheet units — Altium's "point size".
    pub size: f64,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
}

impl Default for SchFont {
    fn default() -> Self {
        Self {
            family: "Times New Roman".into(),
            size: 10.0,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
        }
    }
}

impl SchFont {
    fn face(&self) -> FontFace<'_> {
        FontFace {
            family: &self.family,
            bold: self.bold,
            italic: self.italic,
        }
    }
}

/// Document-wide context the primitive renderers need: the font table, the font for text
/// without one of its own, document parameters for `=Name` indirection, and harness colours.
#[derive(Debug, Clone)]
pub struct SchStyle {
    /// Font table; font id `n` is `fonts[n - 1]`.
    pub fonts: Vec<SchFont>,
    /// Font id used by pins and other text without a font of its own.
    pub system_font: i32,
    /// Document parameters, keyed by upper-case name.
    pub parameters: BTreeMap<String, String>,
    /// Harness colours (fill, border; Altium BGR) by upper-case harness type.
    pub harness_colors: BTreeMap<String, (i32, i32)>,
    /// Draw cross-over hops where wires cross without connecting (an Altium display
    /// preference, not stored in documents).
    pub wire_hops: bool,
    /// Gap between a pin's body end and its name, and between the body end and its number,
    /// in sheet units. Altium keeps these as preferences rather than in documents; the
    /// defaults are measured from Altium's own output.
    pub pin_name_margin: f64,
    pub pin_number_margin: f64,
    /// Visible-grid line colour (an Altium preference).
    pub grid_color: Color,
}

impl Default for SchStyle {
    fn default() -> Self {
        Self {
            fonts: vec![SchFont::default()],
            system_font: 1,
            parameters: BTreeMap::new(),
            harness_colors: BTreeMap::new(),
            wire_hops: true,
            pin_name_margin: 7.0,
            pin_number_margin: 7.5,
            grid_color: Color::rgb(0xA8, 0xA8, 0xA8),
        }
    }
}

impl SchStyle {
    /// Build the font table from header / sheet-record entries (`FontIdCount`, `SizeN`,
    /// `FontNameN`, `BoldN`, `ItalicN`, `UnderlineN`, `StrikeoutN`, `SystemFont`). Keys are
    /// matched case-insensitively; UTF-8 font names (`%UTF8%FontNameN`) win over the
    /// ANSI ones.
    pub fn from_header<'a>(entries: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let map: HashMap<String, &str> = entries
            .into_iter()
            .map(|(k, v)| (k.to_ascii_uppercase(), v))
            .collect();
        let int = |k: &str| map.get(k).and_then(|v| v.trim().parse::<i64>().ok());
        let flag = |k: &str| map.get(k).is_some_and(|v| v.eq_ignore_ascii_case("T"));
        let count = int("FONTIDCOUNT").unwrap_or(0).clamp(0, 256) as usize;
        let mut fonts = Vec::with_capacity(count.max(1));
        for i in 1..=count {
            let family = map
                .get(&format!("%UTF8%FONTNAME{i}"))
                .or_else(|| map.get(&format!("FONTNAME{i}")))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Times New Roman".into());
            fonts.push(SchFont {
                family,
                size: int(&format!("SIZE{i}"))
                    .filter(|s| *s > 0)
                    .unwrap_or(10)
                    .min(1000) as f64,
                bold: flag(&format!("BOLD{i}")),
                italic: flag(&format!("ITALIC{i}")),
                underline: flag(&format!("UNDERLINE{i}")),
                strikeout: flag(&format!("STRIKEOUT{i}")),
            });
        }
        if fonts.is_empty() {
            fonts.push(SchFont::default());
        }
        Self {
            fonts,
            system_font: int("SYSTEMFONT").map_or(1, |f| f as i32),
            ..Self::default()
        }
    }

    /// Style for a whole document: its font table, parameters and harness colours.
    pub fn for_document(doc: &Document) -> Self {
        let mut style = match &doc.sheet_settings {
            Some(s) => Self::from_header(s.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
            None => Self::default(),
        };
        for p in &doc.parameters {
            style
                .parameters
                .entry(p.name.to_ascii_uppercase())
                .or_insert_with(|| p.value.clone());
        }
        for hc in &doc.harness_connectors {
            if let Some(ht) = &hc.harness_type {
                style
                    .harness_colors
                    .entry(ht.text.trim().to_ascii_uppercase())
                    .or_insert((hc.area_color, hc.color));
            }
        }
        style
    }

    /// Font for `id`, falling back to the system font, the first entry, and finally to
    /// Times New Roman 10 when the table is empty.
    pub fn font(&self, id: i32) -> &SchFont {
        static FALLBACK: OnceLock<SchFont> = OnceLock::new();
        let get = |i: i32| (i >= 1).then(|| self.fonts.get(i as usize - 1)).flatten();
        get(id)
            .or_else(|| get(self.system_font))
            .or_else(|| self.fonts.first())
            .unwrap_or_else(|| FALLBACK.get_or_init(SchFont::default))
    }
}

/// Everything a primitive renderer needs besides the drawing context.
struct Scene<'a> {
    t: &'a CoordTransform,
    style: &'a SchStyle,
    /// Points where something can connect (wire, bus and harness vertices, pin ends, power
    /// ports, sheet entries), keyed by raw coordinates. Used to tell which end of a port is
    /// wired.
    connections: HashSet<(i32, i32)>,
    /// Points that carry a junction, so crossing wires there don't hop.
    junctions: HashSet<(i32, i32)>,
    /// Hop positions (raw y) per vertical wire segment, keyed by (x, y_min, y_max).
    hops: HashMap<(i32, i32, i32), Vec<i32>>,
}

impl<'a> Scene<'a> {
    fn new(t: &'a CoordTransform, style: &'a SchStyle) -> Self {
        Self {
            t,
            style,
            connections: HashSet::new(),
            junctions: HashSet::new(),
            hops: HashMap::new(),
        }
    }

    fn pt(&self, p: CoordPoint) -> (f64, f64) {
        self.t.world_to_screen(p)
    }

    fn len(&self, c: Coord) -> f64 {
        self.t.scale_value(c)
    }

    /// Sheet units to pixels.
    fn u(&self, units: f64) -> f64 {
        units * UNIT * self.t.scale
    }

    /// Stroke width for a `LineWidth` index (Smallest, Small, Medium, Large).
    fn stroke(&self, index: i32) -> f64 {
        let units = match index {
            i if i <= 0 => 0.0,
            1 => 1.0,
            2 => 3.0,
            _ => 5.0,
        };
        self.u(units).max(MIN_STROKE)
    }

    /// Stroke width for a line width stored as a coordinate by the codec.
    fn stroke_coord(&self, c: Coord) -> f64 {
        self.stroke(line_width_to_index(c))
    }

    /// Resolve `=Name` indirection against the component, then the document parameters.
    fn resolve<'s>(&self, text: &'s str, component: Option<&Component>) -> Cow<'s, str> {
        let Some(name) = text.strip_prefix('=') else {
            return Cow::Borrowed(text);
        };
        if let Some(c) = component {
            if let Some(p) = c
                .parameters
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(name))
            {
                return Cow::Owned(p.value.clone());
            }
        }
        match self.style.parameters.get(&name.to_ascii_uppercase()) {
            Some(v) => Cow::Owned(v.clone()),
            None => Cow::Borrowed(text),
        }
    }
}

/// Set a dash pattern for an Altium line style (0 solid, 1 dashed, 2 dotted, 3 dash-dot).
fn set_line_style<C: RenderContext>(ctx: &mut C, s: &Scene, style: i32, width: f64) {
    let on = |units: f64| s.u(units).max(width * 1.5);
    match style {
        1 => ctx.set_line_dash(&[on(4.0), on(2.0)]),
        2 => ctx.set_line_dash(&[width.max(1.0), on(2.0)]),
        3 => ctx.set_line_dash(&[on(4.0), on(1.5), width.max(1.0), on(1.5)]),
        _ => ctx.set_line_dash(&[]),
    }
}

// Text

#[derive(Debug, Clone, Copy)]
struct TextSpec {
    font_id: i32,
    color: Color,
    h: TextAnchorH,
    v: TextAnchorV,
    /// Counter-clockwise rotation in degrees about the anchor.
    rotation: f64,
    /// Interpret `\` overline markers.
    overline: bool,
}

impl TextSpec {
    fn new(font_id: i32, color: Color, h: TextAnchorH, v: TextAnchorV) -> Self {
        Self {
            font_id,
            color,
            h,
            v,
            rotation: 0.0,
            overline: false,
        }
    }

    fn rotated(mut self, degrees: f64) -> Self {
        self.rotation = degrees;
        self
    }

    fn overlined(mut self) -> Self {
        self.overline = true;
        self
    }
}

/// Resolved size of a font at the current scale, in pixels.
struct FontPx<'f> {
    font: &'f SchFont,
    em: f64,
    ascent: f64,
    descent: f64,
}

fn font_px<'f>(s: &Scene<'f>, font_id: i32) -> FontPx<'f> {
    let font = s.style.font(font_id);
    let m = text::face_metrics(font.face());
    let em = m.em_for_cell(s.u(font.size));
    FontPx {
        font,
        em,
        ascent: m.ascent * em,
        descent: m.descent * em,
    }
}

/// Baseline offset (screen y, downward) from a text box anchor.
fn baseline_offset(f: &FontPx, v: TextAnchorV) -> f64 {
    match v {
        TextAnchorV::Top => f.ascent,
        TextAnchorV::Middle => (f.ascent - f.descent) * 0.5,
        TextAnchorV::Baseline => 0.0,
        TextAnchorV::Bottom => -f.descent,
    }
}

/// Draw one line of text anchored at screen `(x, y)`.
fn draw_text<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    x: f64,
    y: f64,
    content: &str,
    spec: TextSpec,
) {
    if content.is_empty() {
        return;
    }
    let f = font_px(s, spec.font_id);
    let face = f.font.face();
    let segments = if spec.overline && content.contains('\\') {
        overline::parse(content)
    } else {
        vec![overline::Segment {
            text: content.to_string(),
            overline: false,
        }]
    };
    let plain: String = segments.iter().map(|g| g.text.as_str()).collect();
    let decorated = segments.iter().any(|g| g.overline) || f.font.underline || f.font.strikeout;
    let width = if decorated {
        text::measure(face, f.em, &plain)
    } else {
        0.0
    };

    let rotated = spec.rotation.rem_euclid(360.0) != 0.0;
    let (ox, oy) = if rotated {
        ctx.save_state();
        ctx.translate(x, y);
        ctx.rotate(spec.rotation);
        (0.0, 0.0)
    } else {
        (x, y)
    };
    let baseline = oy + baseline_offset(&f, spec.v);
    ctx.text_face(ox, baseline, f.em, &plain, spec.color, face, spec.h);

    if decorated {
        let left = match spec.h {
            TextAnchorH::Left => ox,
            TextAnchorH::Center => ox - width * 0.5,
            TextAnchorH::Right => ox - width,
        };
        let lw = (f.em * 0.06).max(MIN_STROKE * 0.75);
        let mut cursor = left;
        for g in &segments {
            let w = text::measure(face, f.em, &g.text);
            if g.overline {
                // Altium puts the bar at the top of the text cell.
                let oy = baseline - f.ascent + lw * 0.5;
                ctx.line(cursor, oy, cursor + w, oy, lw, spec.color);
            }
            cursor += w;
        }
        if f.font.underline {
            let uy = baseline + f.em * 0.12;
            ctx.line(left, uy, left + width, uy, lw, spec.color);
        }
        if f.font.strikeout {
            let sy = baseline - f.em * 0.3;
            ctx.line(left, sy, left + width, sy, lw, spec.color);
        }
    }
    if rotated {
        ctx.restore_state();
    }
}

/// Draw text at a world location.
fn draw_text_at<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    at: CoordPoint,
    content: &str,
    spec: TextSpec,
) {
    let (x, y) = s.pt(at);
    draw_text(ctx, s, x, y, content, spec);
}

// Shapes

fn fill_color(is_filled: bool, is_transparent: bool, color: i32) -> Option<Color> {
    is_filled.then(|| {
        let c = bgr(color);
        if is_transparent {
            with_alpha(c, 0x80)
        } else {
            c
        }
    })
}

fn screen_rect(s: &Scene, a: CoordPoint, b: CoordPoint) -> (f64, f64, f64, f64) {
    let (x1, y1) = s.pt(a);
    let (x2, y2) = s.pt(b);
    (x1.min(x2), y1.min(y2), (x2 - x1).abs(), (y2 - y1).abs())
}

fn render_rectangle<C: RenderContext>(ctx: &mut C, s: &Scene, r: &Rectangle) {
    let (x, y, w, h) = screen_rect(s, r.corner1, r.corner2);
    let lw = s.stroke_coord(r.line_width);
    let fill = fill_color(r.is_filled, r.is_transparent, r.fill_color);
    if fill.is_some() {
        ctx.rectangle(x, y, w, h, 0.0, None, fill);
    }
    set_line_style(ctx, s, r.line_style, lw);
    ctx.rectangle(x, y, w, h, lw, Some(bgr(r.color)), None);
    ctx.set_line_dash(&[]);
}

fn render_rounded_rect<C: RenderContext>(ctx: &mut C, s: &Scene, r: &RoundedRectangle) {
    let (x, y, w, h) = screen_rect(s, r.corner1, r.corner2);
    let rx = s.len(r.corner_radius_x);
    let ry = s.len(r.corner_radius_y);
    let lw = s.stroke(r.line_width);
    set_line_style(ctx, s, r.line_style, lw);
    ctx.rounded_rectangle(
        x,
        y,
        w,
        h,
        rx,
        ry,
        lw,
        Some(bgr(r.color)),
        fill_color(r.is_filled, r.is_transparent, r.fill_color),
    );
    ctx.set_line_dash(&[]);
}

fn render_line<C: RenderContext>(ctx: &mut C, s: &Scene, line: &Line) {
    let (x1, y1) = s.pt(line.start);
    let (x2, y2) = s.pt(line.end);
    let lw = s.stroke_coord(line.width);
    set_line_style(ctx, s, line.line_style, lw);
    ctx.line(x1, y1, x2, y2, lw, bgr(line.color));
    ctx.set_line_dash(&[]);
}

fn render_arc<C: RenderContext>(ctx: &mut C, s: &Scene, arc: &Arc) {
    let (cx, cy) = s.pt(arc.center);
    let r = s.len(arc.radius);
    let lw = s.stroke(arc.line_width);
    let color = bgr(arc.color);
    let sweep = (arc.end_angle - arc.start_angle).rem_euclid(360.0);
    if sweep.abs() < 1e-6 || (arc.end_angle - arc.start_angle).abs() >= 359.99 {
        ctx.circle(cx, cy, r, lw, Some(color), None);
    } else {
        ctx.arc(cx, cy, r, arc.start_angle, arc.end_angle, lw, color);
    }
}

fn render_elliptical_arc<C: RenderContext>(ctx: &mut C, s: &Scene, ea: &EllipticalArc) {
    let (cx, cy) = s.pt(ea.center);
    let rx = s.len(ea.primary_radius);
    let ry = s.len(ea.secondary_radius);
    // `LINEWIDTH` holds the same Smallest..Large index as other shapes; the codec reads it
    // as whole sheet units.
    let lw = s.stroke((ea.line_width.to_raw() as f64 / UNIT).round() as i32);
    let color = bgr(ea.color);
    let sweep = super::context::ccw_sweep(ea.start_angle, ea.end_angle);
    if sweep < 1e-6 || (ea.end_angle - ea.start_angle).abs() >= 359.99 {
        ctx.ellipse(cx, cy, rx, ry, lw, Some(color), None);
    } else {
        ctx.elliptical_arc(cx, cy, rx, ry, ea.start_angle, ea.end_angle, lw, color);
    }
}

fn render_pie<C: RenderContext>(ctx: &mut C, s: &Scene, p: &Pie) {
    let (cx, cy) = s.pt(p.center);
    let r = s.len(p.radius);
    let lw = s.stroke(p.line_width);
    let sweep = super::context::ccw_sweep(p.start_angle, p.end_angle);
    let sweep = if sweep == 0.0 { 360.0 } else { sweep };
    const STEPS: u32 = 48;
    let mut pts = vec![(cx, cy)];
    for i in 0..=STEPS {
        let a = (p.start_angle + sweep * i as f64 / STEPS as f64).to_radians();
        pts.push((cx + r * a.cos(), cy - r * a.sin()));
    }
    ctx.polygon(
        &pts,
        lw,
        Some(bgr(p.color)),
        fill_color(p.is_filled, p.is_transparent, p.fill_color),
    );
}

fn render_ellipse<C: RenderContext>(ctx: &mut C, s: &Scene, e: &Ellipse) {
    let (cx, cy) = s.pt(e.center);
    ctx.ellipse(
        cx,
        cy,
        s.len(e.radius_x),
        s.len(e.radius_y),
        s.stroke(e.line_width),
        Some(bgr(e.color)),
        fill_color(e.is_filled, e.is_transparent, e.fill_color),
    );
}

fn render_polygon<C: RenderContext>(ctx: &mut C, s: &Scene, p: &Polygon) {
    let pts: Vec<_> = p.vertices.iter().map(|v| s.pt(*v)).collect();
    if pts.len() < 2 {
        return;
    }
    ctx.polygon(
        &pts,
        s.stroke(p.line_width),
        Some(bgr(p.color)),
        fill_color(p.is_filled, p.is_transparent, p.fill_color),
    );
}

fn render_polyline<C: RenderContext>(ctx: &mut C, s: &Scene, p: &Polyline) {
    let pts: Vec<_> = p.vertices.iter().map(|v| s.pt(*v)).collect();
    if pts.len() < 2 {
        return;
    }
    let color = bgr(p.color);
    let lw = s.stroke(p.line_width);
    set_line_style(ctx, s, p.line_style, lw);
    ctx.polyline(&pts, lw, color);
    ctx.set_line_dash(&[]);
    // End-shape size grows with the shape-size and line-width indices (0..=3 each).
    let size = s.u(2.0
        * (p.line_shape_size.clamp(0, 3) + 1) as f64
        * (p.line_width.clamp(0, 3) + 1) as f64);
    let n = pts.len();
    if p.start_line_shape != 0 {
        render_end_shape(ctx, pts[0], pts[1], p.start_line_shape, size, lw, color);
    }
    if p.end_line_shape != 0 {
        render_end_shape(
            ctx,
            pts[n - 1],
            pts[n - 2],
            p.end_line_shape,
            size,
            lw,
            color,
        );
    }
}

/// Polyline end shape at `tip`, oriented away from `prev`: 1 arrow, 2 solid arrow, 3 tail,
/// 4 solid tail, 5 circle, 6 square.
fn render_end_shape<C: RenderContext>(
    ctx: &mut C,
    tip: (f64, f64),
    prev: (f64, f64),
    shape: i32,
    size: f64,
    lw: f64,
    color: Color,
) {
    let (mut dx, mut dy) = (tip.0 - prev.0, tip.1 - prev.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-6 {
        return;
    }
    dx /= len;
    dy /= len;
    let (px, py) = (-dy, dx);
    let at = |along: f64, across: f64| {
        (
            tip.0 + dx * along + px * across,
            tip.1 + dy * along + py * across,
        )
    };
    match shape {
        1 => {
            let (a, b) = (at(-size, size * 0.5), at(-size, -size * 0.5));
            ctx.polyline(&[a, tip, b], lw, color);
        }
        2 => ctx.polygon(
            &[tip, at(-size, size * 0.5), at(-size, -size * 0.5)],
            lw,
            Some(color),
            Some(color),
        ),
        3 | 4 => {
            // Feathered tail: a chevron set back from the end.
            let pts = [
                at(0.0, size * 0.5),
                at(-size * 0.5, 0.0),
                at(0.0, -size * 0.5),
            ];
            if shape == 4 {
                let back = [
                    at(-size * 0.5, size * 0.5),
                    at(-size, 0.0),
                    at(-size * 0.5, -size * 0.5),
                ];
                let poly = [pts[0], pts[1], pts[2], back[2], back[1], back[0]];
                ctx.polygon(&poly, lw, Some(color), Some(color));
            } else {
                ctx.polyline(&pts, lw, color);
            }
        }
        5 => ctx.circle(tip.0, tip.1, size * 0.35, lw, Some(color), Some(color)),
        6 => {
            let h = size * 0.35;
            ctx.polygon(
                &[at(h, h), at(h, -h), at(-h, -h), at(-h, h)],
                lw,
                Some(color),
                Some(color),
            );
        }
        _ => {}
    }
}

fn render_bezier<C: RenderContext>(ctx: &mut C, s: &Scene, b: &Bezier) {
    let lw = s.stroke(b.line_width);
    let color = bgr(b.color);
    let mut i = 0;
    while i + 3 < b.control_points.len() {
        let p = |k: usize| s.pt(b.control_points[i + k]);
        ctx.cubic_bezier(p(0), p(1), p(2), p(3), lw, color);
        i += 3;
    }
}

// Wiring

fn key(p: CoordPoint) -> (i32, i32) {
    (p.x.to_raw(), p.y.to_raw())
}

/// Hops (raw y values) for every vertical wire segment that a horizontal wire crosses
/// strictly inside both segments, away from junctions.
fn wire_hops(
    wires: &[Wire],
    junctions: &HashSet<(i32, i32)>,
) -> HashMap<(i32, i32, i32), Vec<i32>> {
    let mut horiz = Vec::new();
    let mut vert = Vec::new();
    for w in wires {
        for seg in w.vertices.windows(2) {
            let (a, b) = (key(seg[0]), key(seg[1]));
            if a.1 == b.1 && a.0 != b.0 {
                horiz.push((a.1, a.0.min(b.0), a.0.max(b.0)));
            } else if a.0 == b.0 && a.1 != b.1 {
                vert.push((a.0, a.1.min(b.1), a.1.max(b.1)));
            }
        }
    }
    let mut out: HashMap<(i32, i32, i32), Vec<i32>> = HashMap::new();
    for &(x, y0, y1) in &vert {
        for &(y, x0, x1) in &horiz {
            if x > x0 && x < x1 && y > y0 && y < y1 && !junctions.contains(&(x, y)) {
                out.entry((x, y0, y1)).or_default().push(y);
            }
        }
    }
    for ys in out.values_mut() {
        ys.sort_unstable();
        ys.dedup();
    }
    out
}

fn render_wire<C: RenderContext>(ctx: &mut C, s: &Scene, w: &Wire) {
    if w.vertices.len() < 2 {
        return;
    }
    let color = bgr(w.color);
    let lw = s.stroke(w.line_width);
    set_line_style(ctx, s, w.line_style, lw);
    let hop_r = s.u(2.5);
    if !s.style.wire_hops || s.hops.is_empty() {
        let pts: Vec<_> = w.vertices.iter().map(|v| s.pt(*v)).collect();
        ctx.polyline(&pts, lw, color);
    } else {
        for seg in w.vertices.windows(2) {
            let (a, b) = (key(seg[0]), key(seg[1]));
            let hops = (a.0 == b.0)
                .then(|| s.hops.get(&(a.0, a.1.min(b.1), a.1.max(b.1))))
                .flatten();
            let (p, q) = (s.pt(seg[0]), s.pt(seg[1]));
            let Some(hops) = hops else {
                ctx.line(p.0, p.1, q.0, q.1, lw, color);
                continue;
            };
            // Hops come in world order (bottom up), i.e. decreasing screen y. A hop is
            // skipped when it would reach past the segment end or overlap the previous one.
            let x = p.0;
            let (top, bottom) = (p.1.min(q.1), p.1.max(q.1));
            let mut cursor = bottom;
            for &hy in hops {
                let (_, sy) = s.pt(CoordPoint::new(Coord::from_raw(a.0), Coord::from_raw(hy)));
                if sy + hop_r > cursor || sy - hop_r < top {
                    continue;
                }
                ctx.line(x, cursor, x, sy + hop_r, lw, color);
                // A half circle bulging to the right of the wire.
                ctx.arc(x, sy, hop_r, 270.0, 90.0, lw, color);
                cursor = sy - hop_r;
            }
            ctx.line(x, cursor, x, top, lw, color);
        }
    }
    ctx.set_line_dash(&[]);
}

fn bus_stroke(s: &Scene, index: i32) -> f64 {
    let units = match index {
        i if i <= 0 => 2.0,
        1 => 3.0,
        2 => 5.0,
        _ => 7.0,
    };
    s.u(units).max(2.0)
}

fn render_bus<C: RenderContext>(ctx: &mut C, s: &Scene, b: &Bus) {
    if b.vertices.len() < 2 {
        return;
    }
    let pts: Vec<_> = b.vertices.iter().map(|v| s.pt(*v)).collect();
    let lw = bus_stroke(s, b.line_width);
    set_line_style(ctx, s, b.line_style, lw);
    ctx.polyline(&pts, lw, bgr(b.color));
    ctx.set_line_dash(&[]);
}

fn render_bus_entry<C: RenderContext>(ctx: &mut C, s: &Scene, e: &BusEntry) {
    let (x1, y1) = s.pt(e.location);
    let (x2, y2) = s.pt(e.corner);
    ctx.line(x1, y1, x2, y2, s.stroke(e.line_width.max(1)), bgr(e.color));
}

fn render_signal_harness<C: RenderContext>(ctx: &mut C, s: &Scene, sh: &SignalHarness) {
    if sh.vertices.len() < 2 {
        return;
    }
    let pts: Vec<_> = sh.vertices.iter().map(|v| s.pt(*v)).collect();
    ctx.polyline(&pts, bus_stroke(s, sh.line_width), bgr(sh.color));
}

fn junction_diameter(index: i32) -> f64 {
    match index {
        i if i <= 0 => 4.0,
        1 => 6.0,
        2 => 9.0,
        _ => 12.0,
    }
}

fn render_junction<C: RenderContext>(ctx: &mut C, s: &Scene, j: &Junction) {
    let (cx, cy) = s.pt(j.location);
    let r = (s.u(junction_diameter(j.size.to_raw())) * 0.5).max(1.5);
    // Auto junctions (unlocked) take the auto-junction colour, not their stored one.
    let color = if j.locked { bgr(j.color) } else { NAVY };
    ctx.circle(cx, cy, r, 0.0, None, Some(color));
}

// Text primitives

fn render_label<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    l: &Label,
    component: Option<&Component>,
) {
    if l.is_hidden {
        return;
    }
    let (mut h, v) = justification_anchors(l.justification);
    if l.is_mirrored {
        h = flip_h(h);
    }
    let text = s.resolve(&l.text, component);
    let spec = TextSpec::new(l.font_id, bgr(l.color), h, v)
        .rotated(l.rotation)
        .overlined();
    draw_text_at(ctx, s, l.location, &text, spec);
}

fn render_net_label<C: RenderContext>(ctx: &mut C, s: &Scene, nl: &NetLabel) {
    let (mut h, v) = justification_anchors(nl.justification);
    if nl.is_mirrored {
        h = flip_h(h);
    }
    let spec = TextSpec::new(nl.font_id, bgr(nl.color), h, v)
        .rotated(nl.orientation as f64 * 90.0)
        .overlined();
    draw_text_at(ctx, s, nl.location, &nl.text, spec);
}

/// Part-letter suffix for a multi-part designator (`U1A`), when the component has parts.
fn part_suffix(c: &Component) -> Option<char> {
    // `PartCount` counts the shared part 0 too.
    (c.part_count > 2 && (1..=26).contains(&c.current_part_id))
        .then(|| (b'A' + (c.current_part_id - 1) as u8) as char)
}

fn render_parameter<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    p: &Parameter,
    component: Option<&Component>,
) {
    if !p.is_visible {
        return;
    }
    let (mut h, v) = justification_anchors(p.justification);
    if p.is_mirrored {
        h = flip_h(h);
    }
    let mut value = s.resolve(&p.value, component).into_owned();
    if p.name.eq_ignore_ascii_case("Designator") {
        if let Some(sfx) = component.and_then(part_suffix) {
            value.push(sfx);
        }
    }
    if p.show_name && !p.hide_name {
        value = format!("{}: {value}", p.name);
    }
    let spec = TextSpec::new(p.font_id, bgr(p.color), h, v).rotated(p.orientation as f64 * 90.0);
    draw_text_at(ctx, s, p.location, &value, spec);
}

fn render_text_frame<C: RenderContext>(ctx: &mut C, s: &Scene, tf: &TextFrame) {
    let (x, y, w, h) = screen_rect(s, tf.corner1, tf.corner2);
    if let Some(fill) = fill_color(tf.is_filled, tf.is_transparent, tf.fill_color) {
        ctx.rectangle(x, y, w, h, 0.0, None, Some(fill));
    }
    if tf.show_border {
        let lw = s.stroke(tf.line_width);
        set_line_style(ctx, s, tf.line_style, lw);
        ctx.rectangle(x, y, w, h, lw, Some(bgr(tf.border_color)), None);
        ctx.set_line_dash(&[]);
    }
    if tf.text.is_empty() {
        return;
    }
    let f = font_px(s, tf.font_id);
    let face = f.font.face();
    // `TEXTMARGIN` in whole sheet units; keep at least half a unit off the border.
    let margin = s.u((tf.text_margin.clamp(0, 1000) as f64).max(0.5));
    let avail = (w - 2.0 * margin).max(1.0);
    let mut lines = Vec::new();
    for para in text_frame_paragraphs(&tf.text) {
        if !tf.word_wrap {
            lines.push(para.to_string());
            continue;
        }
        let mut current = String::new();
        for word in para.split(' ') {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if !current.is_empty() && text::measure(face, f.em, &candidate) > avail {
                lines.push(std::mem::replace(&mut current, word.to_string()));
            } else {
                current = candidate;
            }
        }
        lines.push(current);
    }
    let line_h = f.ascent + f.descent;
    // A text frame's `ALIGNMENT` is horizontal only (1 left, 2 centre, 3 right); the text
    // always starts at the top. The codec keeps the raw value in a `TextJustification`.
    let h_anchor = match i32::from(tf.alignment) {
        2 => TextAnchorH::Center,
        3 => TextAnchorH::Right,
        _ => TextAnchorH::Left,
    };
    let tx = match h_anchor {
        TextAnchorH::Left => x + margin,
        TextAnchorH::Center => x + w * 0.5,
        TextAnchorH::Right => x + w - margin,
    };
    let top = y + margin;
    let color = bgr(tf.text_color);
    for (i, line) in lines.iter().enumerate() {
        let ly = top + line_h * i as f64;
        if tf.clip_to_rect && ly + line_h > y + h + 0.5 {
            break;
        }
        draw_text(
            ctx,
            s,
            tx,
            ly,
            line,
            TextSpec::new(tf.font_id, color, h_anchor, TextAnchorV::Top),
        );
    }
}

/// Paragraphs of a text frame. Altium stores a line break as `~1` and a tilde as `~~`;
/// literal CR/LF line breaks are accepted too.
fn text_frame_paragraphs(text: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '~' if chars.peek() == Some(&'1') => {
                chars.next();
                out.push(String::new());
            }
            '~' if chars.peek() == Some(&'~') => {
                chars.next();
                out.last_mut().expect("never empty").push('~');
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(String::new());
            }
            '\n' => out.push(String::new()),
            _ => out.last_mut().expect("never empty").push(c),
        }
    }
    out
}

fn render_image<C: RenderContext>(ctx: &mut C, s: &Scene, image: &Image) {
    let (x, y, w, h) = screen_rect(s, image.corner1, image.corner2);
    match image.image_data.as_deref() {
        Some(bytes) if !bytes.is_empty() => ctx.image(bytes, x, y, w, h),
        _ => {
            let frame = Color::rgb(0x80, 0x80, 0x80);
            ctx.rectangle(x, y, w, h, MIN_STROKE, Some(frame), None);
            ctx.line(x, y, x + w, y + h, MIN_STROKE, frame);
            ctx.line(x + w, y, x, y + h, MIN_STROKE, frame);
        }
    }
    if image.show_border {
        ctx.rectangle(
            x,
            y,
            w,
            h,
            s.stroke(image.line_width),
            Some(bgr(image.border_color)),
            None,
        );
    }
}

// Ports, harnesses and sheet symbols

/// Which ends of a port carry an arrow point: (start, end) along the port.
fn port_points(s: &Scene, port: &Port, harness: bool) -> (bool, bool) {
    if harness {
        return (true, true);
    }
    let vertical = port.style >= 4;
    let start = key(port.location);
    let end = if vertical {
        (start.0, start.1 + port.width.to_raw())
    } else {
        (start.0 + port.width.to_raw(), start.1)
    };
    match port.io_type {
        // Unspecified: the drawing style decides. Horizontal styles name the left (start)
        // or right (end) end; vertical ones the top (end) or bottom (start).
        0 => {
            let (first, second) = match port.style % 4 {
                1 => (true, false),
                2 => (false, true),
                3 => (true, true),
                _ => (false, false),
            };
            if vertical {
                (second, first)
            } else {
                (first, second)
            }
        }
        // Bidirectional.
        3 => (true, true),
        io => {
            // The wired end decides direction: inputs point into the wire, outputs away.
            let wired_end = s.connections.contains(&end) && !s.connections.contains(&start);
            let wired_end = wired_end || port.connected_end == 2;
            let into_wire = io == 2;
            if wired_end == into_wire {
                (false, true)
            } else {
                (true, false)
            }
        }
    }
}

/// Port outline: `location` is the left (or bottom) end, `width` runs along the port and
/// `height` is centred on it.
fn port_outline(s: &Scene, port: &Port, points: (bool, bool)) -> Vec<(f64, f64)> {
    let (x, y) = s.pt(port.location);
    let len = s.len(port.width).max(1.0);
    let half = s.len(port.height).max(2.0) / 2.0;
    let tip = (half * 0.8).min(len / 2.0);
    let vertical = port.style >= 4;
    let to_screen = |u: f64, v: f64| {
        if vertical {
            (x + v, y - u)
        } else {
            (x + u, y + v)
        }
    };
    let mut pts = Vec::with_capacity(6);
    if points.0 {
        pts.push(to_screen(0.0, 0.0));
        pts.push(to_screen(tip, -half));
    } else {
        pts.push(to_screen(0.0, -half));
    }
    if points.1 {
        pts.push(to_screen(len - tip, -half));
        pts.push(to_screen(len, 0.0));
        pts.push(to_screen(len - tip, half));
    } else {
        pts.push(to_screen(len, -half));
        pts.push(to_screen(len, half));
    }
    if points.0 {
        pts.push(to_screen(tip, half));
    } else {
        pts.push(to_screen(0.0, half));
    }
    pts
}

fn render_port<C: RenderContext>(ctx: &mut C, s: &Scene, port: &Port) {
    let harness = port
        .harness_type
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let (mut fill, mut stroke) = (bgr(port.area_color), bgr(port.color));
    if let Some(ht) = harness {
        let (f, b) = s
            .style
            .harness_colors
            .get(&ht.to_ascii_uppercase())
            .copied()
            .unwrap_or((port.harness_color, port.harness_color));
        fill = if f != 0 { bgr(f) } else { HARNESS_FILL };
        stroke = if b != 0 { bgr(b) } else { HARNESS_BORDER };
    }
    let points = port_points(s, port, harness.is_some());
    let pts = port_outline(s, port, points);
    let lw = s.stroke(port.border_width.max(0));
    ctx.polygon(&pts, lw, Some(stroke), Some(fill));
    if port.name.is_empty() {
        return;
    }
    let (x, y) = s.pt(port.location);
    let len = s.len(port.width).max(1.0);
    let half = s.len(port.height).max(2.0) / 2.0;
    let tip = (half * 0.8).min(len / 2.0);
    let inset = tip + s.u(5.0);
    // Alignment: 0 centre, 1 left/bottom, 2 right/top.
    let (along, h) = match port.alignment {
        1 => (inset, TextAnchorH::Left),
        2 => (len - inset, TextAnchorH::Right),
        _ => (len / 2.0, TextAnchorH::Center),
    };
    let color = bgr(port.text_color);
    let vertical = port.style >= 4;
    let spec = TextSpec::new(port.font_id, color, h, TextAnchorV::Middle).overlined();
    if vertical {
        draw_text(ctx, s, x, y - along, &port.name, spec.rotated(90.0));
    } else {
        draw_text(ctx, s, x + along, y, &port.name, spec);
    }
}

/// Harness connector: a box whose primary side is drawn as a brace pointing at the bundle,
/// with each entry's name inside along the opposite edge.
fn render_harness_connector<C: RenderContext>(ctx: &mut C, s: &Scene, hc: &HarnessConnector) {
    let (x, y) = s.pt(hc.location);
    let w = s.len(hc.x_size);
    let h = s.len(hc.y_size);
    let stroke = bgr(hc.color);
    let fill = bgr(hc.area_color);
    let p = s.len(hc.primary_connection_position);
    // Outline in a local frame where the primary side is on the left: u across (0 at the
    // brace tip, len_u at the far edge), v along the primary side from its start.
    let (len_u, len_v) = if hc.side >= 2 { (h, w) } else { (w, h) };
    let to_screen = |u: f64, v: f64| match hc.side {
        1 => (x + w - u, y + v),
        2 => (x + v, y + u),
        3 => (x + v, y + h - u),
        _ => (x + u, y + v),
    };
    // Brace: the side runs `d` in from the tip, with rounded ends and curved flanks
    // converging on the tip at the primary connection point.
    let d = s.u(10.0).min(len_u * 0.25).min(len_v * 0.25);
    let p = p.clamp(2.0 * d, (len_v - 2.0 * d).max(2.0 * d));
    let quarter = |cu: f64, cv: f64, from: f64, to: f64, pts: &mut Vec<(f64, f64)>| {
        const STEPS: usize = 8;
        for i in 0..=STEPS {
            let a = (from + (to - from) * i as f64 / STEPS as f64).to_radians();
            pts.push(to_screen(cu + d * a.cos(), cv + d * a.sin()));
        }
    };
    let mut pts = Vec::new();
    // v grows downward along the side, so angles run clockwise on screen.
    quarter(2.0 * d, d, 270.0, 180.0, &mut pts);
    quarter(0.0, p - d, 0.0, 90.0, &mut pts);
    quarter(0.0, p + d, 270.0, 360.0, &mut pts);
    quarter(2.0 * d, len_v - d, 180.0, 90.0, &mut pts);
    pts.push(to_screen(len_u, len_v));
    pts.push(to_screen(len_u, 0.0));
    ctx.polygon(&pts, s.stroke(hc.line_width), Some(stroke), Some(fill));

    let dot = s.u(0.6).max(1.0);
    let gap = s.u(2.0);
    for e in &hc.entries {
        let d = s.len(e.distance_from_top);
        // Entry side: 0 left, 1 right (distance down from the top), 2 top, 3 bottom
        // (distance in from the left). Names sit inside the body, rotated on top / bottom.
        let (ex, ey, tx, ty, anchor, rotation) = match e.side {
            1 => (x + w, y + d, x + w - gap, y + d, TextAnchorH::Right, 0.0),
            2 => (x + d, y, x + d, y + gap, TextAnchorH::Right, 90.0),
            3 => (x + d, y + h, x + d, y + h - gap, TextAnchorH::Left, 90.0),
            _ => (x, y + d, x + gap, y + d, TextAnchorH::Left, 0.0),
        };
        ctx.circle(ex, ey, dot, 0.0, None, Some(bgr(e.color)));
        if !e.name.is_empty() {
            let spec = TextSpec::new(
                e.text_font_id,
                bgr(e.text_color),
                anchor,
                TextAnchorV::Middle,
            )
            .rotated(rotation)
            .overlined();
            draw_text(ctx, s, tx, ty, &e.name, spec);
        }
    }
    if let Some(ht) = &hc.harness_type {
        if !ht.is_hidden && !ht.text.is_empty() {
            let spec = TextSpec::new(
                ht.font_id,
                bgr(ht.color),
                TextAnchorH::Left,
                TextAnchorV::Bottom,
            );
            draw_text_at(ctx, s, ht.location, &ht.text, spec);
        }
    }
}

fn render_sheet_entry<C: RenderContext>(ctx: &mut C, s: &Scene, ss: &SheetSymbol, e: &SheetEntry) {
    let (x, y) = s.pt(ss.location);
    let w = s.len(ss.x_size);
    let h = s.len(ss.y_size);
    let d = s.len(e.distance_from_top).max(0.0);
    let half = s.u(3.5);
    let len = s.u(15.0).min(if e.side >= 2 { h } else { w } * 0.45);
    let tip = half;
    // Local frame: u inward from the edge, v along the edge.
    let to_screen = |u: f64, v: f64| match e.side {
        1 => (x + w - u, y + d + v),
        2 => (x + d + v, y + u),
        3 => (x + d + v, y + h - u),
        _ => (x + u, y + d + v),
    };
    let harness = e
        .harness_type
        .as_deref()
        .is_some_and(|h| !h.trim().is_empty());
    // IO type: 1 output, 2 input, 3 bidirectional. Inputs point into the sheet.
    let (outer, inner) = match (harness, e.io_type) {
        (true, _) | (_, 3) => (true, true),
        (_, 1) => (true, false),
        (_, 2) => (false, true),
        _ => (false, false),
    };
    let mut pts = Vec::new();
    if outer {
        pts.push(to_screen(0.0, 0.0));
        pts.push(to_screen(tip, -half));
    } else {
        pts.push(to_screen(0.0, -half));
    }
    if inner {
        pts.push(to_screen(len - tip, -half));
        pts.push(to_screen(len, 0.0));
        pts.push(to_screen(len - tip, half));
    } else {
        pts.push(to_screen(len, -half));
        pts.push(to_screen(len, half));
    }
    pts.push(if outer {
        to_screen(tip, half)
    } else {
        to_screen(0.0, half)
    });
    let fill = if harness && e.harness_color != 0 {
        bgr(e.harness_color)
    } else {
        bgr(e.area_color)
    };
    ctx.polygon(&pts, MIN_STROKE, Some(bgr(e.color)), Some(fill));
    if e.name.is_empty() {
        return;
    }
    let (tx, ty) = to_screen(len + s.u(3.0), 0.0);
    let color = bgr(e.text_color);
    let spec = match e.side {
        1 => TextSpec::new(e.font_id, color, TextAnchorH::Right, TextAnchorV::Middle),
        2 => TextSpec::new(e.font_id, color, TextAnchorH::Right, TextAnchorV::Middle).rotated(90.0),
        3 => TextSpec::new(e.font_id, color, TextAnchorH::Left, TextAnchorV::Middle).rotated(90.0),
        _ => TextSpec::new(e.font_id, color, TextAnchorH::Left, TextAnchorV::Middle),
    };
    draw_text(ctx, s, tx, ty, &e.name, spec.overlined());
}

fn render_sheet_symbol<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    ss: &SheetSymbol,
    own_labels: bool,
) {
    let (x, y) = s.pt(ss.location);
    let w = s.len(ss.x_size);
    let h = s.len(ss.y_size);
    let stroke = bgr(ss.color);
    let fill = ss.is_solid.then(|| bgr(ss.area_color));
    ctx.rectangle(x, y, w, h, s.stroke(ss.line_width), Some(stroke), fill);
    if own_labels {
        // Only when the document has no separate name / file-name records.
        let spec = TextSpec::new(
            s.style.system_font,
            stroke,
            TextAnchorH::Left,
            TextAnchorV::Bottom,
        );
        if let Some(name) = &ss.sheet_name {
            draw_text(ctx, s, x, y - s.u(1.0), name, spec);
        }
        if let Some(file) = &ss.file_name {
            draw_text(
                ctx,
                s,
                x,
                y + h + s.u(1.0),
                file,
                TextSpec {
                    v: TextAnchorV::Top,
                    ..spec
                },
            );
        }
    }
    for e in &ss.entries {
        render_sheet_entry(ctx, s, ss, e);
    }
}

fn render_sheet_annotation<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    ann: &BTreeMap<String, String>,
) {
    let get = |k: &str| {
        ann.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    };
    let text = match get("Text") {
        Some(v) if !v.is_empty() => v,
        _ => return,
    };
    if get("IsHidden").is_some_and(|v| v.eq_ignore_ascii_case("T")) {
        return;
    }
    let int = |k: &str| {
        get(k)
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(0)
    };
    let dxp = |k: &str| {
        let raw = int(k)
            .saturating_mul(100_000)
            .saturating_add(int(&format!("{k}_Frac")));
        Coord::from_raw(raw.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
    };
    let at = CoordPoint::new(dxp("Location.X"), dxp("Location.Y"));
    let color = bgr(int("Color") as i32);
    let font = int("FontID") as i32;
    let spec = TextSpec::new(font, color, TextAnchorH::Left, TextAnchorV::Bottom)
        .rotated(int("Orientation") as f64 * 90.0);
    draw_text_at(ctx, s, at, text, spec);
}

// Directives

/// No-ERC marker. The "thick cross" variant is drawn as four arms clear of the centre.
fn render_no_erc<C: RenderContext>(ctx: &mut C, s: &Scene, n: &NoErc) {
    let (x, y) = s.pt(n.location);
    let color = bgr(n.color);
    let symbol = n.symbol.as_deref().unwrap_or("").to_ascii_lowercase();
    let r = s.u(4.0);
    let lw = s
        .u(if symbol.contains("thick") { 0.8 } else { 0.5 })
        .max(MIN_STROKE);
    let d = std::f64::consts::FRAC_1_SQRT_2;
    if symbol.contains("thick") {
        let inner = s.u(1.5);
        for (sx, sy) in [(1.0, 1.0), (1.0, -1.0), (-1.0, 1.0), (-1.0, -1.0)] {
            ctx.line(
                x + sx * inner * d,
                y + sy * inner * d,
                x + sx * r * d,
                y + sy * r * d,
                lw,
                color,
            );
        }
    } else if symbol.contains("checkbox") {
        let h = r * d;
        ctx.rectangle(x - h, y - h, 2.0 * h, 2.0 * h, lw, Some(color), None);
        ctx.line(x - h * 0.6, y, x - h * 0.1, y + h * 0.5, lw, color);
        ctx.line(
            x - h * 0.1,
            y + h * 0.5,
            x + h * 0.6,
            y - h * 0.6,
            lw,
            color,
        );
    } else if symbol.contains("triangle") {
        let h = r * d;
        ctx.polygon(
            &[(x, y - h), (x + h, y + h), (x - h, y + h)],
            lw,
            Some(color),
            None,
        );
    } else {
        let h = if symbol.contains("small") { r * 0.5 } else { r } * d;
        ctx.line(x - h, y - h, x + h, y + h, lw, color);
        ctx.line(x - h, y + h, x + h, y - h, lw, color);
    }
}

/// Parameter-set directive: a short stem from the attachment point to a circled "i", with the
/// set's name beyond it. `orientation` points the stem (0 right, 1 up, 2 left, 3 down).
fn render_parameter_set<C: RenderContext>(ctx: &mut C, s: &Scene, ps: &ParameterSet) {
    let (x, y) = s.pt(ps.location);
    let color = bgr(ps.color);
    let lw = MIN_STROKE.max(s.u(0.5));
    let tiny = ps.style == 1;
    let (stem, radius) = if tiny { (3.0, 2.5) } else { (6.0, 6.5) };
    let quadrant = ps.orientation.rem_euclid(4);
    let dir = match quadrant {
        0 => (1.0, 0.0),
        1 => (0.0, -1.0),
        2 => (-1.0, 0.0),
        _ => (0.0, 1.0),
    };
    let at = |along: f64| (x + dir.0 * s.u(along), y + dir.1 * s.u(along));
    let (sx, sy) = at(stem);
    ctx.line(x, y, sx, sy, lw, color);
    let (cx, cy) = at(stem + radius);
    let r = s.u(radius);
    ctx.circle(cx, cy, r, lw, Some(color), None);
    if !tiny {
        // The "i": a dot above a short bar, always upright.
        ctx.circle(
            cx,
            cy - r * 0.55,
            (r * 0.12).max(0.6),
            0.0,
            None,
            Some(color),
        );
        ctx.line(cx, cy - r * 0.25, cx, cy + r * 0.6, lw, color);
    }
    if let Some(name) = ps.name.as_deref().filter(|n| !n.is_empty()) {
        let end = stem + 2.0 * radius + 0.5;
        let (tx, ty) = at(end);
        let (h, v) = match quadrant {
            0 => (TextAnchorH::Left, TextAnchorV::Middle),
            2 => (TextAnchorH::Right, TextAnchorV::Middle),
            3 => (TextAnchorH::Center, TextAnchorV::Top),
            _ => (TextAnchorH::Center, TextAnchorV::Bottom),
        };
        draw_text(
            ctx,
            s,
            tx,
            ty,
            name,
            TextSpec::new(s.style.system_font, color, h, v),
        );
    }
}

fn render_blanket<C: RenderContext>(ctx: &mut C, s: &Scene, b: &Blanket) {
    let pts: Vec<_> = b.vertices.iter().map(|v| s.pt(*v)).collect();
    if pts.len() < 2 {
        return;
    }
    let lw = s.stroke(b.line_width);
    set_line_style(ctx, s, b.line_style, lw);
    let fill = b.is_solid.then(|| {
        with_alpha(
            bgr(b.area_color),
            if b.is_transparent { 0x40 } else { 0xFF },
        )
    });
    ctx.polygon(&pts, lw, Some(bgr(b.color)), fill);
    ctx.set_line_dash(&[]);
}

// Pins

/// Draw pin name and number in a frame where the pin's body end is the origin, the body lies
/// toward +x when `body_right` and the pin runs along the x axis.
fn render_pin_texts<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    pin: &Pin,
    body_right: bool,
    name_color: Color,
    number_color: Color,
) {
    let side = if body_right { 1.0 } else { -1.0 };
    if pin.show_name {
        if let Some(name) = pin.name.as_deref().filter(|n| !n.is_empty()) {
            let font = if pin.name_font_mode == 1 {
                pin.name_custom_font_id
            } else {
                s.style.system_font
            };
            let h = if body_right {
                TextAnchorH::Left
            } else {
                TextAnchorH::Right
            };
            let spec = TextSpec::new(font, name_color, h, TextAnchorV::Middle).overlined();
            draw_text(ctx, s, side * s.u(s.style.pin_name_margin), 0.0, name, spec);
        }
    }
    if pin.show_designator {
        if let Some(d) = pin.designator.as_deref().filter(|d| !d.is_empty()) {
            let font = if pin.designator_font_mode == 1 {
                pin.designator_custom_font_id
            } else {
                s.style.system_font
            };
            let h = if body_right {
                TextAnchorH::Right
            } else {
                TextAnchorH::Left
            };
            let spec = TextSpec::new(font, number_color, h, TextAnchorV::Baseline);
            draw_text(
                ctx,
                s,
                -side * s.u(s.style.pin_number_margin),
                -s.u(PIN_NUMBER_LIFT),
                d,
                spec,
            );
        }
    }
}

/// Electrical-type arrows drawn on the pin just outside the body: inputs point into the
/// body, outputs out of it, bidirectional pins get both. `out` is the unit vector from the
/// body end toward the pin's free end.
fn render_pin_electrical<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    electrical: PinElectricalType,
    x: f64,
    y: f64,
    out: (f64, f64),
    color: Color,
) {
    use PinElectricalType as E;
    let (len, half, gap) = (s.u(5.0), s.u(2.0), s.u(1.0));
    let perp = (-out.1, out.0);
    let at = |along: f64, across: f64| {
        (
            x + out.0 * along + perp.0 * across,
            y + out.1 * along + perp.1 * across,
        )
    };
    let lw = MIN_STROKE;
    match electrical {
        E::Input => {
            ctx.polygon(
                &[at(gap, 0.0), at(gap + len, half), at(gap + len, -half)],
                lw,
                Some(color),
                None,
            );
        }
        E::Output => {
            ctx.polygon(
                &[at(gap + len, 0.0), at(gap, half), at(gap, -half)],
                lw,
                Some(color),
                None,
            );
        }
        E::InputOutput => {
            ctx.polygon(
                &[at(gap, 0.0), at(gap + len, half), at(gap + len, -half)],
                lw,
                Some(color),
                None,
            );
            let o = gap + len;
            ctx.polygon(
                &[at(o + len, 0.0), at(o, half), at(o, -half)],
                lw,
                Some(color),
                None,
            );
        }
        _ => {}
    }
}

/// IEEE symbol at the body edge: outer-edge dot (inverted) and inner-edge clock.
fn render_pin_ieee<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    pin: &Pin,
    x: f64,
    y: f64,
    out: (f64, f64),
    color: Color,
) {
    let lw = MIN_STROKE;
    if pin.symbol_outer_edge == 1 {
        let r = s.u(1.5);
        ctx.circle(x + out.0 * r, y + out.1 * r, r, lw, Some(color), None);
    }
    if pin.symbol_inner_edge == 3 {
        let (d, h) = (s.u(3.0), s.u(2.0));
        let perp = (-out.1, out.0);
        let a = (x + perp.0 * h, y + perp.1 * h);
        let b = (x - out.0 * d, y - out.1 * d);
        let c = (x - perp.0 * h, y - perp.1 * h);
        ctx.polyline(&[a, b, c], lw, color);
    }
}

fn render_pin<C: RenderContext>(ctx: &mut C, s: &Scene, pin: &Pin, show_hidden: bool) {
    if pin.is_hidden && !show_hidden {
        return;
    }
    let (sx, sy) = s.pt(pin.location);
    let len = s.len(pin.length);
    let color = bgr(pin.color);
    let out = match pin.orientation {
        PinOrientation::Right => (1.0, 0.0),
        PinOrientation::Left => (-1.0, 0.0),
        PinOrientation::Up => (0.0, -1.0),
        PinOrientation::Down => (0.0, 1.0),
    };
    let (ex, ey) = (sx + out.0 * len, sy + out.1 * len);
    let outer_dot = pin.symbol_outer_edge == 1;
    let start = if outer_dot { s.u(3.0).min(len) } else { 0.0 };
    ctx.line(
        sx + out.0 * start,
        sy + out.1 * start,
        ex,
        ey,
        s.stroke(1),
        color,
    );
    render_pin_ieee(ctx, s, pin, sx, sy, out, color);
    render_pin_electrical(ctx, s, pin.electrical_type, sx, sy, out, color);

    let name_color = if pin.name_font_mode == 1 && pin.name_custom_color != 0 {
        bgr(pin.name_custom_color)
    } else {
        color
    };
    let number_color = if pin.designator_font_mode == 1 && pin.designator_custom_color != 0 {
        bgr(pin.designator_custom_color)
    } else {
        color
    };
    // Horizontal pins draw directly; vertical ones in a frame turned 90° so their text
    // reads bottom-to-top, as Altium draws it.
    let (body_right, rotation) = match pin.orientation {
        PinOrientation::Left => (true, 0.0),
        PinOrientation::Right => (false, 0.0),
        PinOrientation::Down => (true, 90.0),
        PinOrientation::Up => (false, 90.0),
    };
    ctx.save_state();
    ctx.translate(sx, sy);
    if rotation != 0.0 {
        ctx.rotate(rotation);
    }
    render_pin_texts(ctx, s, pin, body_right, name_color, number_color);
    ctx.restore_state();
}

// Power ports

/// One stroke of a power-port glyph, in sheet units in a frame where the port points
/// along +x from its hotspot and y runs across it.
enum Glyph {
    Line(&'static [(f64, f64)]),
    Closed(&'static [(f64, f64)]),
    Circle(f64, f64, f64),
}

/// Glyph strokes for a power-port style and how far the glyph reaches along the port.
fn power_glyph(style: PowerPortStyle) -> (&'static [Glyph], f64) {
    use PowerPortStyle as S;
    match style {
        S::Circle => (
            &[
                Glyph::Line(&[(0.0, 0.0), (5.0, 0.0)]),
                Glyph::Circle(7.5, 0.0, 2.5),
            ],
            10.0,
        ),
        S::Arrow => (
            &[
                Glyph::Line(&[(0.0, 0.0), (5.0, 0.0)]),
                Glyph::Closed(&[(5.0, -2.5), (10.0, 0.0), (5.0, 2.5)]),
            ],
            10.0,
        ),
        S::Bar => (
            &[
                Glyph::Line(&[(0.0, 0.0), (10.0, 0.0)]),
                Glyph::Line(&[(10.0, -5.0), (10.0, 5.0)]),
            ],
            10.0,
        ),
        S::Wave => (
            &[
                Glyph::Line(&[(0.0, 0.0), (7.5, 0.0)]),
                Glyph::Line(&[
                    (7.5, -4.0),
                    (8.9, -3.0),
                    (9.5, -2.0),
                    (8.9, -1.0),
                    (7.5, 0.0),
                    (6.1, 1.0),
                    (5.5, 2.0),
                    (6.1, 3.0),
                    (7.5, 4.0),
                ]),
            ],
            10.0,
        ),
        S::PowerGround => (
            &[
                Glyph::Line(&[(0.0, 0.0), (10.0, 0.0)]),
                Glyph::Line(&[(10.0, -10.0), (10.0, 10.0)]),
                Glyph::Line(&[(13.0, -7.0), (13.0, 7.0)]),
                Glyph::Line(&[(16.0, -4.0), (16.0, 4.0)]),
                Glyph::Line(&[(19.0, -1.0), (19.0, 1.0)]),
            ],
            19.0,
        ),
        S::SignalGround => (
            &[
                Glyph::Line(&[(0.0, 0.0), (10.0, 0.0)]),
                Glyph::Closed(&[(10.0, -10.0), (20.0, 0.0), (10.0, 10.0)]),
            ],
            20.0,
        ),
        S::Earth => (
            &[
                Glyph::Line(&[(0.0, 0.0), (10.0, 0.0)]),
                Glyph::Line(&[(20.0, -15.0), (10.0, -10.0), (10.0, 10.0), (20.0, 5.0)]),
                Glyph::Line(&[(10.0, 0.0), (20.0, -5.0)]),
            ],
            20.0,
        ),
        S::GostArrow => (
            &[
                Glyph::Line(&[(0.0, 0.0), (10.0, 0.0)]),
                Glyph::Line(&[(5.0, -2.5), (10.0, 0.0), (5.0, 2.5)]),
            ],
            10.0,
        ),
        S::GostPowerGround | S::GostEarth => (
            &[
                Glyph::Line(&[(0.0, 0.0), (16.0, 0.0)]),
                Glyph::Line(&[(16.0, -10.0), (16.0, 10.0)]),
                Glyph::Line(&[(20.0, -6.0), (20.0, 6.0)]),
                Glyph::Line(&[(24.0, -3.0), (24.0, 3.0)]),
            ],
            24.0,
        ),
        S::GostBar => (
            &[
                Glyph::Line(&[(0.0, 0.0), (20.0, 0.0)]),
                Glyph::Line(&[(20.0, -10.0), (20.0, 10.0)]),
            ],
            20.0,
        ),
    }
}

/// Off-sheet connector, "Right" style: two chevrons pointing away from the hotspot.
const OFF_SHEET_RIGHT: [Glyph; 3] = [
    Glyph::Line(&[(0.0, 0.0), (2.0, 0.0)]),
    Glyph::Line(&[(2.0, -3.0), (5.0, 0.0), (2.0, 3.0)]),
    Glyph::Line(&[(5.0, -3.0), (8.0, 0.0), (5.0, 3.0)]),
];

/// Off-sheet connector, "Left" style: the chevrons point back at the hotspot.
const OFF_SHEET_LEFT: [Glyph; 3] = [
    Glyph::Line(&[(0.0, 0.0), (2.0, 0.0)]),
    Glyph::Line(&[(5.0, -3.0), (2.0, 0.0), (5.0, 3.0)]),
    Glyph::Line(&[(8.0, -3.0), (5.0, 0.0), (8.0, 3.0)]),
];

fn render_power_object<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    po: &PowerObject,
    component: Option<&Component>,
) {
    let (sx, sy) = s.pt(po.location);
    let color = bgr(po.color);
    let quadrant = ((po.rotation / 90.0).round() as i64).rem_euclid(4);
    // Off-sheet connectors reuse `STYLE` for their direction: 0 left, 1 right.
    let (glyph, reach): (&[Glyph], f64) = if po.is_cross_sheet_connector {
        if i32::from(po.style) == 0 {
            (&OFF_SHEET_LEFT, 8.0)
        } else {
            (&OFF_SHEET_RIGHT, 8.0)
        }
    } else {
        power_glyph(po.style)
    };
    let gost = !po.is_cross_sheet_connector
        && matches!(
            po.style,
            PowerPortStyle::GostArrow
                | PowerPortStyle::GostPowerGround
                | PowerPortStyle::GostEarth
                | PowerPortStyle::GostBar
        );
    let lw = s.u(if gost { 2.0 } else { 1.0 }).max(MIN_STROKE);
    ctx.save_state();
    ctx.translate(sx, sy);
    ctx.rotate(quadrant as f64 * 90.0);
    if po.is_mirrored {
        ctx.scale(1.0, -1.0);
    }
    let p = |&(x, y): &(f64, f64)| (s.u(x), s.u(y));
    for g in glyph {
        match g {
            Glyph::Line(pts) => ctx.polyline(&pts.iter().map(p).collect::<Vec<_>>(), lw, color),
            Glyph::Closed(pts) => ctx.polygon(
                &pts.iter().map(p).collect::<Vec<_>>(),
                lw,
                Some(color),
                None,
            ),
            Glyph::Circle(x, y, r) => ctx.circle(s.u(*x), s.u(*y), s.u(*r), lw, Some(color), None),
        }
    }
    ctx.restore_state();

    // The net name stays upright, beyond the glyph in the direction the port points.
    if po.show_net_name && !po.text.is_empty() {
        let net = s.resolve(&po.text, component);
        let (dx, dy, h, v) = match quadrant {
            0 => (reach + 3.5, 0.0, TextAnchorH::Left, TextAnchorV::Middle),
            2 => (-reach - 3.5, 0.0, TextAnchorH::Right, TextAnchorV::Middle),
            3 => (0.0, reach + 0.5, TextAnchorH::Center, TextAnchorV::Top),
            _ => (0.0, -reach - 0.5, TextAnchorH::Center, TextAnchorV::Bottom),
        };
        let spec = TextSpec::new(po.font_id, color, h, v).overlined();
        draw_text(ctx, s, sx + s.u(dx), sy + s.u(dy), &net, spec);
    }
}

// Sheet

/// Paper, grid, border with reference zones, and the standard title block.
fn render_sheet<C: RenderContext>(ctx: &mut C, s: &Scene, sheet: &SheetInfo, grid: bool) {
    let rect = sheet.rect();
    let (x0, y0, w, h) = screen_rect(s, rect.min, rect.max);
    ctx.rectangle(x0, y0, w, h, 0.0, None, Some(bgr(sheet.area_color)));

    // A border band wider than half the sheet would turn the inner frame inside out.
    let max_margin = sheet.width.to_raw().min(sheet.height.to_raw()) / 2;
    let m = if sheet.border_on && sheet.margin.to_raw() < max_margin {
        sheet.margin.to_raw().max(0)
    } else {
        0
    };
    let inner = CoordRect::from_xyxy(
        Coord::from_raw(m),
        Coord::from_raw(m),
        Coord::from_raw(sheet.width.to_raw() - m),
        Coord::from_raw(sheet.height.to_raw() - m),
    );
    if grid {
        if let Some(pitch) = sheet.visible_grid {
            render_grid(ctx, s, inner, pitch);
        }
    }
    let color = bgr(sheet.border_color);
    let lw = MIN_STROKE;
    if sheet.border_on {
        ctx.rectangle(x0, y0, w, h, lw, Some(color), None);
        let (ix, iy, iw, ih) = screen_rect(s, inner.min, inner.max);
        ctx.rectangle(ix, iy, iw, ih, lw, Some(color), None);
        if sheet.reference_zones_on && m > 0 {
            render_zones(ctx, s, sheet, (x0, y0, w, h), (ix, iy, iw, ih), color);
        }
    }
    if sheet.title_block_on {
        render_title_block(ctx, s, sheet, inner, color);
    }
}

fn render_grid<C: RenderContext>(ctx: &mut C, s: &Scene, area: CoordRect, pitch: Coord) {
    let step = pitch.to_raw().max(1);
    // Fade the grid out as it gets dense, and drop it once it would be noise, as Altium
    // does when zoomed out.
    let fade = ((s.len(pitch) - 4.0) / 10.0).clamp(0.0, 1.0);
    if fade <= 0.0 {
        return;
    }
    let base = s.style.grid_color;
    let grid = with_alpha(base, (fade * f64::from(base.a)).round() as u8);
    let lw = MIN_STROKE * 0.75;
    // Grid lines at multiples of the pitch, in i64 so the sheet edges can't overflow.
    let step = i64::from(step);
    let lines = |lo: i32, hi: i32| {
        let first = (i64::from(lo) + step - 1).div_euclid(step) * step;
        (0..)
            .map(move |i| first + i * step)
            .take_while(move |v| *v <= i64::from(hi))
            .map(|v| Coord::from_raw(v as i32))
    };
    for x in lines(area.min.x.to_raw(), area.max.x.to_raw()) {
        let (a, b) = (
            s.pt(CoordPoint::new(x, area.min.y)),
            s.pt(CoordPoint::new(x, area.max.y)),
        );
        ctx.line(a.0, a.1, b.0, b.1, lw, grid);
    }
    for y in lines(area.min.y.to_raw(), area.max.y.to_raw()) {
        let (a, b) = (
            s.pt(CoordPoint::new(area.min.x, y)),
            s.pt(CoordPoint::new(area.max.x, y)),
        );
        ctx.line(a.0, a.1, b.0, b.1, lw, grid);
    }
}

/// Column numbers along the top and bottom bands, row letters (A at the top) down the sides.
/// Zones divide the whole sheet, not the area inside the border.
fn render_zones<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    sheet: &SheetInfo,
    outer: (f64, f64, f64, f64),
    inner: (f64, f64, f64, f64),
    color: Color,
) {
    let (ox, oy, ow, oh) = outer;
    let (ix, iy, iw, ih) = inner;
    let lw = MIN_STROKE;
    let spec = TextSpec::new(
        s.style.system_font,
        color,
        TextAnchorH::Center,
        TextAnchorV::Middle,
    );
    let top_band = (oy + iy) * 0.5;
    let bottom_band = (iy + ih + oy + oh) * 0.5;
    for i in 0..sheet.zones_x {
        let a = ox + ow * i as f64 / sheet.zones_x as f64;
        if i > 0 {
            ctx.line(a, oy, a, iy, lw, color);
            ctx.line(a, iy + ih, a, oy + oh, lw, color);
        }
        let c = ox + ow * (i as f64 + 0.5) / sheet.zones_x as f64;
        let label = (i + 1).to_string();
        draw_text(ctx, s, c, top_band, &label, spec);
        draw_text(ctx, s, c, bottom_band, &label, spec);
    }
    let left_band = (ox + ix) * 0.5;
    let right_band = (ix + iw + ox + ow) * 0.5;
    for i in 0..sheet.zones_y {
        let a = oy + oh * i as f64 / sheet.zones_y as f64;
        if i > 0 {
            ctx.line(ox, a, ix, a, lw, color);
            ctx.line(ix + iw, a, ox + ow, a, lw, color);
        }
        let c = oy + oh * (i as f64 + 0.5) / sheet.zones_y as f64;
        let label = zone_letter(i);
        draw_text(ctx, s, left_band, c, &label, spec);
        draw_text(ctx, s, right_band, c, &label, spec);
    }
}

/// Zone row label: A..Z, then AA, AB, ...
fn zone_letter(i: u32) -> String {
    let mut n = i;
    let mut out = Vec::new();
    loop {
        out.push((b'A' + (n % 26) as u8) as char);
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    out.iter().rev().collect()
}

/// Altium's standard title block, flush with the inner frame's bottom-right corner. Only the
/// sheet size is filled in: Altium fills date, time and file from the editor session, and
/// title, number or revision appear only where the sheet places special-string labels.
/// The ANSI block is drawn with the same layout.
fn render_title_block<C: RenderContext>(
    ctx: &mut C,
    s: &Scene,
    sheet: &SheetInfo,
    inner: CoordRect,
    color: Color,
) {
    // Block layout in sheet units, origin at its bottom-left: 350 wide, 80 tall; a title
    // row, a size / number / revision row, then date+file / sheet+drawn-by rows.
    const W: f64 = 350.0;
    const H: f64 = 80.0;
    let right = inner.max.x.to_raw() as f64 / UNIT;
    let bottom = inner.min.y.to_raw() as f64 / UNIT;
    let left = right - W;
    if left < inner.min.x.to_raw() as f64 / UNIT {
        return;
    }
    let pt = |x: f64, y: f64| {
        s.pt(CoordPoint::new(
            Coord::from_raw(((left + x) * UNIT) as i32),
            Coord::from_raw(((bottom + y) * UNIT) as i32),
        ))
    };
    let lw = MIN_STROKE;
    let line = |ctx: &mut C, x1: f64, y1: f64, x2: f64, y2: f64| {
        let (a, b) = (pt(x1, y1), pt(x2, y2));
        ctx.line(a.0, a.1, b.0, b.1, lw, color);
    };
    for (x1, y1, x2, y2) in [
        (0.0, 0.0, W, 0.0),
        (0.0, H, W, H),
        (0.0, 0.0, 0.0, H),
        (W, 0.0, W, H),
        (0.0, 50.0, W, 50.0),
        (0.0, 30.0, W, 30.0),
        (50.0, 30.0, 50.0, 50.0),
        (250.0, 0.0, 250.0, 50.0),
    ] {
        line(ctx, x1, y1, x2, y2);
    }
    let caption = TextSpec::new(
        s.style.system_font,
        color,
        TextAnchorH::Left,
        TextAnchorV::Bottom,
    );
    let mut text = |x: f64, y: f64, t: &str| {
        let (a, b) = pt(x, y);
        draw_text(ctx, s, a, b, t, caption);
    };
    text(3.0, 70.0, "Title");
    text(3.0, 41.0, "Size");
    text(53.0, 41.0, "Number");
    text(253.0, 41.0, "Revision");
    text(3.0, 17.0, "Date:");
    text(3.0, 5.0, "File:");
    text(253.0, 17.0, "Sheet");
    text(310.0, 17.0, "of");
    text(253.0, 5.0, "Drawn By:");
    if let Some(size) = sheet.style_name {
        text(8.0, 32.0, size);
    }
}

// Entry points

/// Whether a component-owned primitive belongs to the part (and display mode) being shown: shared
/// primitives have `OWNERPARTID` <= 0.
pub fn part_visible(c: &PrimitiveCommon, component: &Component) -> bool {
    component.shows(c)
}

fn render_component_in<C: RenderContext>(ctx: &mut C, s: &Scene, component: &Component) {
    let comp = Some(component);
    let vis = |c: &PrimitiveCommon| component.shows(c);
    // Filled shapes first, then strokes, then pins and text.
    for r in component.rectangles.iter().filter(|x| vis(&x.common)) {
        render_rectangle(ctx, s, r);
    }
    for r in component
        .rounded_rectangles
        .iter()
        .filter(|x| vis(&x.common))
    {
        render_rounded_rect(ctx, s, r);
    }
    for p in component.polygons.iter().filter(|x| vis(&x.common)) {
        render_polygon(ctx, s, p);
    }
    for e in component.ellipses.iter().filter(|x| vis(&x.common)) {
        render_ellipse(ctx, s, e);
    }
    for p in component.pies.iter().filter(|x| vis(&x.common)) {
        render_pie(ctx, s, p);
    }
    for tf in component.text_frames.iter().filter(|x| vis(&x.common)) {
        render_text_frame(ctx, s, tf);
    }
    for img in component.images.iter().filter(|x| vis(&x.common)) {
        render_image(ctx, s, img);
    }
    for ea in component.elliptical_arcs.iter().filter(|x| vis(&x.common)) {
        render_elliptical_arc(ctx, s, ea);
    }
    for l in component.lines.iter().filter(|x| vis(&x.common)) {
        render_line(ctx, s, l);
    }
    for a in component.arcs.iter().filter(|x| vis(&x.common)) {
        render_arc(ctx, s, a);
    }
    for p in component.polylines.iter().filter(|x| vis(&x.common)) {
        render_polyline(ctx, s, p);
    }
    for b in component.beziers.iter().filter(|x| vis(&x.common)) {
        render_bezier(ctx, s, b);
    }
    for w in component.wires.iter().filter(|x| vis(&x.common)) {
        render_wire(ctx, s, w);
    }
    for j in component.junctions.iter().filter(|x| vis(&x.common)) {
        render_junction(ctx, s, j);
    }
    for pin in component.pins.iter().filter(|x| vis(&x.common)) {
        render_pin(ctx, s, pin, component.show_hidden_pins);
    }
    for l in component.labels.iter().filter(|x| vis(&x.common)) {
        render_label(ctx, s, l, comp);
    }
    for p in component.parameters.iter().filter(|x| vis(&x.common)) {
        render_parameter(ctx, s, p, comp);
    }
    for nl in component.net_labels.iter().filter(|x| vis(&x.common)) {
        render_net_label(ctx, s, nl);
    }
    for po in component.power_objects.iter().filter(|x| vis(&x.common)) {
        render_power_object(ctx, s, po, comp);
    }
}

/// Render one component with the default style (Times New Roman 10 for all text).
pub fn render_component<C: RenderContext>(ctx: &mut C, component: &Component, t: &CoordTransform) {
    render_component_with_style(ctx, component, t, &SchStyle::default());
}

/// Render one component with an explicit style, e.g. a library's font table.
pub fn render_component_with_style<C: RenderContext>(
    ctx: &mut C,
    component: &Component,
    t: &CoordTransform,
    style: &SchStyle,
) {
    let s = Scene::new(t, style);
    render_component_in(ctx, &s, component);
}

/// Render a whole sheet, including the paper, grid and border.
pub fn render_document<C: RenderContext>(ctx: &mut C, document: &Document, t: &CoordTransform) {
    render_document_with_style(ctx, document, t, &SchStyle::for_document(document), true);
}

/// Render a whole sheet with an explicit style; `grid` draws the sheet's visible grid.
pub fn render_document_with_style<C: RenderContext>(
    ctx: &mut C,
    document: &Document,
    t: &CoordTransform,
    style: &SchStyle,
    grid: bool,
) {
    let mut s = Scene::new(t, style);
    let vertices = document
        .wires
        .iter()
        .flat_map(|w| &w.vertices)
        .chain(document.buses.iter().flat_map(|b| &b.vertices))
        .chain(document.signal_harnesses.iter().flat_map(|h| &h.vertices));
    s.connections.extend(vertices.map(|v| key(*v)));
    for ss in &document.sheet_symbols {
        let (x, y) = (ss.location.x, ss.location.y);
        for e in &ss.entries {
            let d = e.distance_from_top;
            let at = match e.side {
                1 => CoordPoint::new(x + ss.x_size, y - d),
                2 => CoordPoint::new(x + d, y),
                3 => CoordPoint::new(x + d, y - ss.y_size),
                _ => CoordPoint::new(x, y - d),
            };
            s.connections.insert(key(at));
        }
    }
    for c in &document.components {
        for p in c.pins.iter().filter(|p| c.shows(&p.common)) {
            let end = match p.orientation {
                PinOrientation::Right => CoordPoint::new(p.location.x + p.length, p.location.y),
                PinOrientation::Left => CoordPoint::new(p.location.x - p.length, p.location.y),
                PinOrientation::Up => CoordPoint::new(p.location.x, p.location.y + p.length),
                PinOrientation::Down => CoordPoint::new(p.location.x, p.location.y - p.length),
            };
            s.connections.insert(key(end));
        }
    }
    for po in &document.power_objects {
        s.connections.insert(key(po.location));
    }
    for j in &document.junctions {
        s.junctions.insert(key(j.location));
    }
    if style.wire_hops {
        s.hops = wire_hops(&document.wires, &s.junctions);
    }

    if let Some(sheet) = document.sheet() {
        render_sheet(ctx, &s, &sheet, grid);
    }

    // Filled document-level shapes behind everything else.
    for r in &document.rectangles {
        render_rectangle(ctx, &s, r);
    }
    for r in &document.rounded_rectangles {
        render_rounded_rect(ctx, &s, r);
    }
    for p in &document.polygons {
        render_polygon(ctx, &s, p);
    }
    for e in &document.ellipses {
        render_ellipse(ctx, &s, e);
    }
    for p in &document.pies {
        render_pie(ctx, &s, p);
    }
    for b in &document.blankets {
        render_blanket(ctx, &s, b);
    }
    for tf in &document.text_frames {
        render_text_frame(ctx, &s, tf);
    }
    for img in &document.images {
        render_image(ctx, &s, img);
    }
    for c in &document.components {
        render_component_in(ctx, &s, c);
    }
    for l in &document.lines {
        render_line(ctx, &s, l);
    }
    for a in &document.arcs {
        render_arc(ctx, &s, a);
    }
    for ea in &document.elliptical_arcs {
        render_elliptical_arc(ctx, &s, ea);
    }
    for p in &document.polylines {
        render_polyline(ctx, &s, p);
    }
    for b in &document.beziers {
        render_bezier(ctx, &s, b);
    }
    for b in &document.buses {
        render_bus(ctx, &s, b);
    }
    for be in &document.bus_entries {
        render_bus_entry(ctx, &s, be);
    }
    for sh in &document.signal_harnesses {
        render_signal_harness(ctx, &s, sh);
    }
    for w in &document.wires {
        render_wire(ctx, &s, w);
    }
    for hc in &document.harness_connectors {
        render_harness_connector(ctx, &s, hc);
    }
    let own_labels = document.sheet_name_annotations.is_empty()
        && document.sheet_filename_annotations.is_empty();
    for ss in &document.sheet_symbols {
        render_sheet_symbol(ctx, &s, ss, own_labels);
    }
    for p in &document.ports {
        render_port(ctx, &s, p);
    }
    for j in &document.junctions {
        render_junction(ctx, &s, j);
    }
    for n in &document.no_ercs {
        render_no_erc(ctx, &s, n);
    }
    for ps in &document.parameter_sets {
        render_parameter_set(ctx, &s, ps);
    }
    for ann in document
        .sheet_name_annotations
        .iter()
        .chain(&document.sheet_filename_annotations)
    {
        render_sheet_annotation(ctx, &s, ann);
    }
    for l in &document.labels {
        render_label(ctx, &s, l, None);
    }
    // Document-level parameters belong to the sheet itself, to sim models, or to graphical
    // owners (port cross-references, sheet symbols, directives). Only the last are drawn.
    // Harness connectors are numbered within the `Additional` stream, so their indices
    // would collide with main-stream owners; none of them owns a drawn parameter.
    let shown_owners: HashSet<i32> = document
        .ports
        .iter()
        .map(|p| &p.common)
        .chain(document.sheet_symbols.iter().map(|p| &p.common))
        .chain(document.parameter_sets.iter().map(|p| &p.common))
        .chain(document.blankets.iter().map(|p| &p.common))
        .filter_map(|c| c.source_index)
        .collect();
    for p in document
        .parameters
        .iter()
        .filter(|p| shown_owners.contains(&p.common.owner_index))
    {
        render_parameter(ctx, &s, p, None);
    }
    for nl in &document.net_labels {
        render_net_label(ctx, &s, nl);
    }
    for po in &document.power_objects {
        render_power_object(ctx, &s, po, None);
    }
}

impl Component {
    pub fn render_svg(&self, options: RenderOptions) -> String {
        self.render_svg_with_style(options, &SchStyle::default())
    }

    pub fn render_png(&self, options: RenderOptions) -> Result<Vec<u8>, String> {
        self.render_png_with_style(options, &SchStyle::default())
    }

    /// SVG with an explicit style (e.g. the owning library's font table).
    pub fn render_svg_with_style(&self, options: RenderOptions, style: &SchStyle) -> String {
        let t = CoordTransform::fit(
            self.bounds(),
            options.width,
            options.height,
            options.padding,
        );
        let mut ctx = SvgContext::new(options);
        render_component_with_style(&mut ctx, self, &t, style);
        ctx.finish()
    }

    /// PNG with an explicit style (e.g. the owning library's font table).
    pub fn render_png_with_style(
        &self,
        options: RenderOptions,
        style: &SchStyle,
    ) -> Result<Vec<u8>, String> {
        let t = CoordTransform::fit(
            self.bounds(),
            options.width,
            options.height,
            options.padding,
        );
        let mut ctx = super::raster::TinySkiaContext::new(options);
        render_component_with_style(&mut ctx, self, &t, style);
        ctx.encode_png()
    }
}

impl crate::sch::Library {
    /// Style carrying this library's font table, for rendering its components.
    pub fn render_style(&self) -> SchStyle {
        SchStyle::from_header(
            self.file_header_parameters
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        )
    }
}

impl Document {
    pub fn render_svg(&self, options: RenderOptions) -> String {
        let t = CoordTransform::fit(
            self.bounds(),
            options.width,
            options.height,
            options.padding,
        );
        let mut ctx = SvgContext::new(options);
        render_document_with_style(
            &mut ctx,
            self,
            &t,
            &SchStyle::for_document(self),
            options.show_grid,
        );
        ctx.finish()
    }

    pub fn render_png(&self, options: RenderOptions) -> Result<Vec<u8>, String> {
        let t = CoordTransform::fit(
            self.bounds(),
            options.width,
            options.height,
            options.padding,
        );
        let mut ctx = super::raster::TinySkiaContext::new(options);
        render_document_with_style(
            &mut ctx,
            self,
            &t,
            &SchStyle::for_document(self),
            options.show_grid,
        );
        ctx.encode_png()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_table_parses_case_insensitively() {
        let style = SchStyle::from_header([
            ("FontIdCount", "2"),
            ("Size1", "10"),
            ("FontName1", "Times New Roman"),
            ("SIZE2", "20"),
            ("FONTNAME2", "Arial"),
            ("Bold2", "T"),
            ("SystemFont", "2"),
        ]);
        assert_eq!(style.fonts.len(), 2);
        assert_eq!(style.font(2).family, "Arial");
        assert!(style.font(2).bold);
        assert_eq!(style.font(2).size, 20.0);
        // Unknown ids fall back to the system font.
        assert_eq!(style.font(9).family, "Arial");
        assert_eq!(style.font(0).family, "Arial");
    }

    fn svg_of(doc: &Document) -> String {
        doc.render_svg(RenderOptions {
            width: 800,
            height: 600,
            ..RenderOptions::default()
        })
    }

    fn pt(x: f64, y: f64) -> CoordPoint {
        CoordPoint::new(Coord::from_mils(x * 10.0), Coord::from_mils(y * 10.0))
    }

    fn settings(pairs: &[(&str, &str)]) -> Option<BTreeMap<String, String>> {
        Some(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn empty_font_table_falls_back() {
        let style = SchStyle {
            fonts: Vec::new(),
            ..SchStyle::default()
        };
        assert_eq!(style.font(3).family, "Times New Roman");
    }

    #[test]
    fn text_frame_paragraphs_unescape() {
        assert_eq!(text_frame_paragraphs("a~1b"), ["a", "b"]);
        assert_eq!(text_frame_paragraphs("a\r\nb"), ["a", "b"]);
        assert_eq!(text_frame_paragraphs("x~~1"), ["x~1"]);
        assert_eq!(text_frame_paragraphs("~"), ["~"]);
    }

    #[test]
    fn text_frame_alignment_is_horizontal_and_top_down() {
        let mut doc = Document::default();
        for (text, alignment) in [("LEFTCOL", 1), ("MIDCOL", 2), ("RIGHTCOL", 3)] {
            doc.text_frames.push(TextFrame {
                corner1: pt(0.0, 0.0),
                corner2: pt(200.0, 100.0),
                text: text.into(),
                alignment: TextJustification::try_from(alignment).unwrap(),
                ..TextFrame::default()
            });
        }
        let svg = svg_of(&doc);
        let attrs = |text: &str| {
            let end = svg.find(&format!(">{text}</text>")).expect(text);
            svg[svg[..end].rfind("<text").unwrap()..end].to_string()
        };
        assert!(attrs("LEFTCOL").contains("text-anchor=\"start\""));
        assert!(attrs("MIDCOL").contains("text-anchor=\"middle\""));
        assert!(attrs("RIGHTCOL").contains("text-anchor=\"end\""));
        // First line in the top tenth of the frame (the frame spans the whole canvas height).
        let y: f64 = attrs("LEFTCOL")
            .split(" y=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(y < 120.0, "baseline at {y}");
    }

    #[test]
    fn harness_connectors_do_not_reveal_sheet_parameters() {
        let mut doc = Document::default();
        doc.parameters.push(Parameter {
            name: "Secret".into(),
            value: "SHEETPARAM".into(),
            is_visible: true,
            location: pt(50.0, 50.0),
            ..Parameter::default()
        });
        let mut hc = HarnessConnector {
            location: pt(0.0, 100.0),
            x_size: Coord::from_mils(400.0),
            y_size: Coord::from_mils(600.0),
            ..HarnessConnector::default()
        };
        // Numbered within the `Additional` stream, so it starts at 0 like the sheet owner.
        hc.common.source_index = Some(0);
        doc.harness_connectors.push(hc);
        assert!(!svg_of(&doc).contains("SHEETPARAM"));
    }

    #[test]
    fn vertical_port_styles_point_the_named_end() {
        let t = CoordTransform::fit(
            CoordRect::from_xyxy(
                Coord::ZERO,
                Coord::ZERO,
                Coord::from_mils(2000.0),
                Coord::from_mils(2000.0),
            ),
            200,
            200,
            0,
        );
        let style = SchStyle::default();
        let s = Scene::new(&t, &style);
        let port = |style| Port {
            location: pt(100.0, 50.0),
            width: Coord::from_mils(1000.0),
            height: Coord::from_mils(100.0),
            style,
            ..Port::default()
        };
        // Location is the bottom end; style 5 is "Top", 6 "Bottom".
        assert_eq!(port_points(&s, &port(5), false), (false, true));
        assert_eq!(port_points(&s, &port(6), false), (true, false));
        assert_eq!(port_points(&s, &port(1), false), (true, false));
    }

    #[test]
    fn border_follows_the_flag_and_title_block_stays_generic() {
        let mut doc = Document {
            sheet_settings: settings(&[("SheetStyle", "0"), ("TitleBlockOn", "T")]),
            ..Document::default()
        };
        doc.parameters.push(Parameter {
            name: "Title".into(),
            value: "TITLEVALUE".into(),
            ..Parameter::default()
        });
        let svg = svg_of(&doc);
        assert!(
            !svg.contains("TITLEVALUE"),
            "the block only fills in the sheet size"
        );
        assert!(svg.contains(">A4<"));
        assert!(!svg.contains(">1<"), "no border, so no zone labels");
        doc.sheet_settings = settings(&[("SheetStyle", "0"), ("BorderOn", "T")]);
        assert!(svg_of(&doc).contains(">1<"));
    }

    #[test]
    fn damaged_values_render_without_panicking() {
        let mut doc = Document {
            sheet_settings: settings(&[
                ("UseCustomSheet", "T"),
                ("CustomX", "999999999999999999"),
                ("CustomY", "1000"),
                ("CustomXZones", "100000000"),
                ("BorderOn", "T"),
                ("VisibleGridOn", "T"),
                ("VisibleGridSize", "1"),
            ]),
            ..Document::default()
        };
        doc.sheet_name_annotations.push(
            [
                ("Text", "X"),
                ("Location.X", "99999999999999999999"),
                ("Location.Y", "-99999999999999"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        );
        doc.polylines.push(Polyline {
            vertices: vec![pt(0.0, 0.0), pt(10.0, 0.0)],
            line_shape_size: i32::MAX,
            line_width: i32::MAX,
            end_line_shape: 2,
            ..Polyline::default()
        });
        doc.arcs.push(Arc {
            center: pt(5.0, 5.0),
            radius: Coord::from_mils(20.0),
            start_angle: 1e17,
            end_angle: -3e15,
            ..Arc::default()
        });
        let svg = svg_of(&doc);
        assert!(svg.ends_with("</svg>"));
        assert!(
            svg.len() < 2_000_000,
            "zones and grid stay bounded: {} bytes",
            svg.len()
        );
        doc.render_png(RenderOptions::default()).unwrap();
    }

    #[test]
    fn translucent_colours_use_opacity_attributes() {
        let doc = Document {
            sheet_settings: settings(&[
                ("UseCustomSheet", "T"),
                ("CustomX", "1000"),
                ("CustomY", "1000"),
                ("VisibleGridOn", "T"),
                ("VisibleGridSize", "10"),
            ]),
            ..Document::default()
        };
        // 600 px for 1000 units: a 10-unit pitch is 6 px, inside the fade range.
        let svg = svg_of(&doc);
        assert!(svg.contains("stroke-opacity="), "faded grid");
        let eight_digit = svg.match_indices('#').any(|(i, _)| {
            svg[i + 1..]
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .count()
                == 8
        });
        assert!(!eight_digit, "no #RRGGBBAA colours");
    }

    #[test]
    fn off_sheet_connector_direction_follows_style() {
        let connector = |style| {
            let mut doc = Document::default();
            doc.power_objects.push(PowerObject {
                location: pt(0.0, 0.0),
                is_cross_sheet_connector: true,
                style,
                ..PowerObject::default()
            });
            doc.wires.push(Wire {
                vertices: vec![pt(-20.0, 0.0), pt(20.0, 5.0)],
                ..Wire::default()
            });
            svg_of(&doc)
        };
        assert_ne!(
            connector(PowerPortStyle::Circle),
            connector(PowerPortStyle::Arrow)
        );
    }

    #[test]
    fn zone_letters_wrap() {
        assert_eq!(zone_letter(0), "A");
        assert_eq!(zone_letter(25), "Z");
        assert_eq!(zone_letter(26), "AA");
    }

    #[test]
    fn crossing_wires_hop_but_junctions_do_not() {
        let p = |x: f64, y: f64| CoordPoint::new(Coord::from_mils(x), Coord::from_mils(y));
        let wire = |a, b| Wire {
            vertices: vec![a, b],
            ..Wire::default()
        };
        let wires = [
            wire(p(0.0, 0.0), p(0.0, 1000.0)),
            wire(p(-500.0, 500.0), p(500.0, 500.0)),
        ];
        let hops = wire_hops(&wires, &HashSet::new());
        assert_eq!(hops.len(), 1);
        let mut junctions = HashSet::new();
        junctions.insert(key(p(0.0, 500.0)));
        assert!(wire_hops(&wires, &junctions).is_empty());
        // A T (end on the other wire) is a connection, not a crossing.
        let tee = [
            wire(p(0.0, 0.0), p(0.0, 500.0)),
            wire(p(-500.0, 500.0), p(500.0, 500.0)),
        ];
        assert!(wire_hops(&tee, &HashSet::new()).is_empty());
    }
}
