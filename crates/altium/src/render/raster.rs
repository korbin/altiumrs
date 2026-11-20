//! tiny-skia-backed raster context. Text is shaped with cosmic-text and filled as vector
//! glyph outlines, so it stays crisp under any rotation, mirroring or scale.

use cosmic_text::{Buffer, CacheKey, CacheKeyFlags, Command};
use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, StrokeDash, Transform,
};

use super::context::{RenderContext, RenderOptions, TextAnchorH, TextAnchorV, TextStyle, ccw_sweep};
use super::text::{self, FontFace};
use crate::color::Color;

/// Em size outlines are fetched at before scaling to the drawn size.
const OUTLINE_SIZE: f32 = 64.0;

pub struct TinySkiaContext {
    pixmap: Pixmap,
    /// Current transform stack. The active transform is the last entry.
    stack: Vec<Transform>,
    /// Dash pattern for strokes (empty = solid).
    dash: Vec<f32>,
}

impl TinySkiaContext {
    pub fn new(options: RenderOptions) -> Self {
        let mut pixmap = Pixmap::new(options.width, options.height).expect("non-zero size");
        if let Some(bg) = options.background {
            pixmap.fill(to_skia(bg));
        }
        Self {
            pixmap,
            stack: vec![Transform::identity()],
            dash: Vec::new(),
        }
    }

    /// Encode the canvas as PNG bytes.
    pub fn encode_png(&self) -> Result<Vec<u8>, String> {
        self.pixmap
            .encode_png()
            .map_err(|e| format!("png encode: {e}"))
    }

    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    fn xform(&self) -> Transform {
        *self.stack.last().expect("transform stack underflow")
    }

    fn xform_mut(&mut self) -> &mut Transform {
        self.stack.last_mut().expect("transform stack underflow")
    }

    fn stroke(&self, width: f64) -> Stroke {
        let mut s = stroke(width);
        if !self.dash.is_empty() {
            s.line_cap = LineCap::Butt;
            s.dash = StrokeDash::new(self.dash.clone(), 0.0);
        }
        s
    }

    /// Fill the glyph outlines of a shaped buffer with the first line's baseline at `y` and
    /// its left edge at `x`, in the frame `world`. Further lines follow at the buffer's line
    /// spacing.
    fn fill_glyphs(&mut self, buffer: &Buffer, x: f32, y: f32, world: Transform, color: Color) {
        let mut fs = text::lock(text::font_system());
        let mut sc = text::lock(text::swash_cache());
        let mut pb = PathBuilder::new();
        let mut first_line = None;
        for run in buffer.layout_runs() {
            let line_dy = run.line_y - *first_line.get_or_insert(run.line_y);
            for g in run.glyphs.iter() {
                // Outlines are fetched at one reference size and scaled, so the cache holds
                // each glyph once whatever sizes text is drawn at.
                let (key, _, _) = CacheKey::new(
                    g.font_id,
                    g.glyph_id,
                    OUTLINE_SIZE,
                    (0.0, 0.0),
                    g.cache_key_flags,
                );
                let Some(cmds) = sc.get_outline_commands(&mut fs, key) else { continue };
                let k = g.font_size / OUTLINE_SIZE;
                let gx = x + g.x + g.font_size * g.x_offset;
                let gy = y + line_dy + g.y - g.font_size * g.y_offset;
                // Synthetic italic: shear by the same 14° cosmic-text uses for its bitmaps.
                let skew = if g.cache_key_flags.contains(CacheKeyFlags::FAKE_ITALIC) {
                    14f32.to_radians().tan()
                } else {
                    0.0
                };
                // Outline space is y-up with its origin on the baseline.
                let map = |px: f32, py: f32| (gx + (px + py * skew) * k, gy - py * k);
                for c in cmds {
                    match *c {
                        Command::MoveTo(v) => {
                            let (a, b) = map(v.x, v.y);
                            pb.move_to(a, b);
                        }
                        Command::LineTo(v) => {
                            let (a, b) = map(v.x, v.y);
                            pb.line_to(a, b);
                        }
                        Command::QuadTo(c1, v) => {
                            let (a, b) = map(c1.x, c1.y);
                            let (c, d) = map(v.x, v.y);
                            pb.quad_to(a, b, c, d);
                        }
                        Command::CurveTo(c1, c2, v) => {
                            let (a, b) = map(c1.x, c1.y);
                            let (c, d) = map(c2.x, c2.y);
                            let (e, f) = map(v.x, v.y);
                            pb.cubic_to(a, b, c, d, e, f);
                        }
                        Command::Close => pb.close(),
                    }
                }
            }
        }
        drop(sc);
        drop(fs);
        if let Some(path) = pb.finish() {
            self.pixmap
                .fill_path(&path, &fill_paint(color), FillRule::Winding, world, None);
        }
    }
}

/// Angles (degrees) along a counter-clockwise arc, at most 5° apart, ending exactly on the
/// end angle. The step count comes from the sweep, so huge or odd angles can't stall it.
fn arc_angles(start: f64, end: f64) -> impl Iterator<Item = f64> {
    let start = start.rem_euclid(360.0);
    let sweep = ccw_sweep(start, end);
    let steps = (sweep / 5.0).ceil().clamp(1.0, 72.0) as usize;
    (0..=steps).map(move |i| start + sweep * i as f64 / steps as f64)
}

fn to_skia(c: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a)
}

fn fill_paint(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(to_skia(c));
    p.anti_alias = true;
    p
}

fn stroke(width: f64) -> Stroke {
    Stroke {
        width: width.max(0.1) as f32,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }
}

impl RenderContext for TinySkiaContext {
    fn line(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, width: f64, color: Color) {
        let mut pb = PathBuilder::new();
        pb.move_to(x1 as f32, y1 as f32);
        pb.line_to(x2 as f32, y2 as f32);
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        self.pixmap
            .stroke_path(&path, &fill_paint(color), &self.stroke(width), xform, None);
    }

    fn rectangle(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        stroke_width: f64,
        stroke_color: Option<Color>,
        fill: Option<Color>,
    ) {
        let Some(rect) = tiny_skia::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32)
        else {
            // Zero width or height: nothing to fill, and the outline is a line.
            if let Some(c) = stroke_color {
                self.line(x, y, x + w, y + h, stroke_width, c);
            }
            return;
        };
        let mut pb = PathBuilder::new();
        pb.push_rect(rect);
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        if let Some(c) = fill {
            self.pixmap
                .fill_path(&path, &fill_paint(c), FillRule::Winding, xform, None);
        }
        if let Some(c) = stroke_color {
            self.pixmap
                .stroke_path(&path, &fill_paint(c), &self.stroke(stroke_width), xform, None);
        }
    }

    fn rounded_rectangle(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        rx: f64,
        ry: f64,
        stroke_width: f64,
        stroke_color: Option<Color>,
        fill: Option<Color>,
    ) {
        let rx = rx.min(w * 0.5).max(0.0) as f32;
        let ry = ry.min(h * 0.5).max(0.0) as f32;
        if rx <= 0.0 || ry <= 0.0 {
            return self.rectangle(x, y, w, h, stroke_width, stroke_color, fill);
        }
        let mut pb = PathBuilder::new();
        let x = x as f32;
        let y = y as f32;
        let w = w as f32;
        let h = h as f32;
        // Approximate the rounded corners with elliptical arcs (4-segment SVG-style).
        pb.move_to(x + rx, y);
        pb.line_to(x + w - rx, y);
        pb.quad_to(x + w, y, x + w, y + ry);
        pb.line_to(x + w, y + h - ry);
        pb.quad_to(x + w, y + h, x + w - rx, y + h);
        pb.line_to(x + rx, y + h);
        pb.quad_to(x, y + h, x, y + h - ry);
        pb.line_to(x, y + ry);
        pb.quad_to(x, y, x + rx, y);
        pb.close();
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        if let Some(c) = fill {
            self.pixmap
                .fill_path(&path, &fill_paint(c), FillRule::Winding, xform, None);
        }
        if let Some(c) = stroke_color {
            self.pixmap
                .stroke_path(&path, &fill_paint(c), &self.stroke(stroke_width), xform, None);
        }
    }

    fn circle(
        &mut self,
        cx: f64,
        cy: f64,
        radius: f64,
        stroke_width: f64,
        stroke_color: Option<Color>,
        fill: Option<Color>,
    ) {
        let mut pb = PathBuilder::new();
        pb.push_circle(cx as f32, cy as f32, radius as f32);
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        if let Some(c) = fill {
            self.pixmap
                .fill_path(&path, &fill_paint(c), FillRule::Winding, xform, None);
        }
        if let Some(c) = stroke_color {
            self.pixmap
                .stroke_path(&path, &fill_paint(c), &self.stroke(stroke_width), xform, None);
        }
    }

    fn ellipse(
        &mut self,
        cx: f64,
        cy: f64,
        rx: f64,
        ry: f64,
        stroke_width: f64,
        stroke_color: Option<Color>,
        fill: Option<Color>,
    ) {
        // Approximate the ellipse with a polyline.
        const STEPS: usize = 64;
        let mut pb = PathBuilder::new();
        for i in 0..=STEPS {
            let t = (i as f64 / STEPS as f64) * std::f64::consts::TAU;
            let x = cx + rx * t.cos();
            let y = cy - ry * t.sin();
            if i == 0 {
                pb.move_to(x as f32, y as f32);
            } else {
                pb.line_to(x as f32, y as f32);
            }
        }
        pb.close();
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        if let Some(c) = fill {
            self.pixmap
                .fill_path(&path, &fill_paint(c), FillRule::Winding, xform, None);
        }
        if let Some(c) = stroke_color {
            self.pixmap
                .stroke_path(&path, &fill_paint(c), &self.stroke(stroke_width), xform, None);
        }
    }

    fn arc(
        &mut self,
        cx: f64,
        cy: f64,
        radius: f64,
        start_angle: f64,
        end_angle: f64,
        stroke_width: f64,
        color: Color,
    ) {
        let mut pb = PathBuilder::new();
        for (i, a) in arc_angles(start_angle, end_angle).enumerate() {
            let r = a.to_radians();
            let x = (cx + radius * r.cos()) as f32;
            let y = (cy - radius * r.sin()) as f32;
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        self.pixmap.stroke_path(
            &path,
            &fill_paint(color),
            &self.stroke(stroke_width),
            xform,
            None,
        );
    }

    fn elliptical_arc(
        &mut self,
        cx: f64,
        cy: f64,
        rx: f64,
        ry: f64,
        start_angle: f64,
        end_angle: f64,
        stroke_width: f64,
        color: Color,
    ) {
        let mut pb = PathBuilder::new();
        for (i, a) in arc_angles(start_angle, end_angle).enumerate() {
            let r = a.to_radians();
            let x = (cx + rx * r.cos()) as f32;
            let y = (cy - ry * r.sin()) as f32;
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        self.pixmap.stroke_path(
            &path,
            &fill_paint(color),
            &self.stroke(stroke_width),
            xform,
            None,
        );
    }

    fn polyline(&mut self, points: &[(f64, f64)], stroke_width: f64, color: Color) {
        if points.is_empty() {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(points[0].0 as f32, points[0].1 as f32);
        for (x, y) in &points[1..] {
            pb.line_to(*x as f32, *y as f32);
        }
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        self.pixmap.stroke_path(
            &path,
            &fill_paint(color),
            &self.stroke(stroke_width),
            xform,
            None,
        );
    }

    fn polygon(
        &mut self,
        points: &[(f64, f64)],
        stroke_width: f64,
        stroke_color: Option<Color>,
        fill: Option<Color>,
    ) {
        if points.is_empty() {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(points[0].0 as f32, points[0].1 as f32);
        for (x, y) in &points[1..] {
            pb.line_to(*x as f32, *y as f32);
        }
        pb.close();
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        if let Some(c) = fill {
            self.pixmap
                .fill_path(&path, &fill_paint(c), FillRule::Winding, xform, None);
        }
        if let Some(c) = stroke_color {
            self.pixmap
                .stroke_path(&path, &fill_paint(c), &self.stroke(stroke_width), xform, None);
        }
    }

    fn cubic_bezier(
        &mut self,
        p0: (f64, f64),
        p1: (f64, f64),
        p2: (f64, f64),
        p3: (f64, f64),
        width: f64,
        color: Color,
    ) {
        let mut pb = PathBuilder::new();
        pb.move_to(p0.0 as f32, p0.1 as f32);
        pb.cubic_to(
            p1.0 as f32,
            p1.1 as f32,
            p2.0 as f32,
            p2.1 as f32,
            p3.0 as f32,
            p3.1 as f32,
        );
        let Some(path) = pb.finish() else { return };
        let xform = self.xform();
        self.pixmap
            .stroke_path(&path, &fill_paint(color), &self.stroke(width), xform, None);
    }

    fn text_styled(
        &mut self,
        x: f64,
        y: f64,
        size: f64,
        content: &str,
        color: Color,
        style: TextStyle,
    ) {
        if content.is_empty() || size <= 0.0 {
            return;
        }
        let face = FontFace {
            family: "sans-serif",
            bold: style.bold,
            italic: style.italic,
        };
        let Some(buffer) = text::with_attrs(face, |fs, attrs| text::shape(fs, attrs, size, content))
        else {
            return;
        };
        let m = text::face_metrics(face);
        let text_w = text::buffer_width(&buffer) as f32;
        let (asc, desc) = ((m.ascent * size) as f32, (m.descent * size) as f32);
        // Extra height of the lines after the first.
        let lines = buffer.layout_runs().count().max(1);
        let below = (lines - 1) as f32 * buffer.metrics().line_height;
        let dx = match style.h_anchor {
            TextAnchorH::Left => 0.0,
            TextAnchorH::Center => -text_w * 0.5,
            TextAnchorH::Right => -text_w,
        };
        // First baseline below the anchor point; the block is anchored as a whole.
        let dy = match style.v_anchor {
            TextAnchorV::Top => asc,
            TextAnchorV::Middle => (asc - desc - below) * 0.5,
            TextAnchorV::Baseline => 0.0,
            TextAnchorV::Bottom => -desc - below,
        };
        let world = self.xform().pre_concat(
            Transform::from_translate(x as f32, y as f32).pre_rotate(-style.rotation as f32),
        );
        self.fill_glyphs(&buffer, dx, dy, world, color);
    }

    fn text_face(
        &mut self,
        x: f64,
        y: f64,
        em: f64,
        content: &str,
        color: Color,
        face: FontFace,
        h_anchor: TextAnchorH,
    ) {
        if content.is_empty() || em <= 0.0 {
            return;
        }
        let Some(buffer) = text::with_attrs(face, |fs, attrs| text::shape(fs, attrs, em, content))
        else {
            return;
        };
        let w = text::buffer_width(&buffer);
        let left = match h_anchor {
            TextAnchorH::Left => x,
            TextAnchorH::Center => x - w * 0.5,
            TextAnchorH::Right => x - w,
        };
        let world = self.xform();
        self.fill_glyphs(&buffer, left as f32, y as f32, world, color);
    }

    fn set_line_dash(&mut self, pattern: &[f64]) {
        self.dash = pattern.iter().map(|v| (*v as f32).max(0.01)).collect();
        // tiny-skia wants an even, non-empty pattern.
        if self.dash.len() % 2 == 1 {
            let again = self.dash.clone();
            self.dash.extend(again);
        }
    }

    fn save_state(&mut self) {
        let cur = self.xform();
        self.stack.push(cur);
    }

    fn restore_state(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        }
    }

    fn translate(&mut self, dx: f64, dy: f64) {
        *self.xform_mut() = self
            .xform_mut()
            .pre_concat(Transform::from_translate(dx as f32, dy as f32));
    }

    fn rotate(&mut self, degrees: f64) {
        // Caller-side convention: ccw positive (math). Skia is cw positive.
        *self.xform_mut() = self
            .xform_mut()
            .pre_concat(Transform::from_rotate(-degrees as f32));
    }

    fn scale(&mut self, sx: f64, sy: f64) {
        *self.xform_mut() = self
            .xform_mut()
            .pre_concat(Transform::from_scale(sx as f32, sy as f32));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn painted(ctx: &TinySkiaContext, x: u32, y: u32) -> bool {
        let p = ctx.pixmap().pixel(x, y).expect("inside the canvas");
        p.red() < 128 && p.green() < 128 && p.blue() < 128
    }

    #[test]
    fn multi_line_text_stacks_its_lines() {
        let mut ctx = TinySkiaContext::new(RenderOptions {
            width: 200,
            height: 200,
            padding: 0,
            background: Some(Color::WHITE),
            ..RenderOptions::default()
        });
        ctx.text_styled(10.0, 10.0, 30.0, "MMMM\nMMMM", Color::BLACK, TextStyle {
            v_anchor: TextAnchorV::Top,
            ..TextStyle::default()
        });
        let inked_rows: Vec<u32> = (0..200)
            .filter(|&y| (0..200).any(|x| painted(&ctx, x, y)))
            .collect();
        let span = inked_rows.last().unwrap() - inked_rows.first().unwrap();
        assert!(span > 45, "two lines of 30 px text, inked rows span {span}");
    }

    #[test]
    fn huge_arc_angles_finish() {
        let mut ctx = TinySkiaContext::new(RenderOptions {
            width: 50,
            height: 50,
            padding: 0,
            background: Some(Color::WHITE),
            ..RenderOptions::default()
        });
        ctx.arc(25.0, 25.0, 10.0, 1e17, -1e17, 1.0, Color::BLACK);
        ctx.elliptical_arc(25.0, 25.0, 10.0, 5.0, f64::MAX, 1.0, 1.0, Color::BLACK);
        ctx.rectangle(5.0, 5.0, 0.0, 20.0, 1.0, Some(Color::BLACK), Some(Color::BLACK));
        assert!(painted(&ctx, 5, 15), "a zero-width rectangle draws as its edge");
        assert!(!painted(&ctx, 0, 0), "and not as a 1x1 box at the origin");
    }

    #[test]
    fn arc_wrapping_through_zero_draws_the_counter_clockwise_half() {
        let mut ctx = TinySkiaContext::new(RenderOptions {
            width: 100,
            height: 100,
            padding: 0,
            background: Some(Color::WHITE),
            ..RenderOptions::default()
        });
        // 270° to 90° counter-clockwise is the right half.
        ctx.arc(50.0, 50.0, 30.0, 270.0, 90.0, 4.0, Color::BLACK);
        assert!(painted(&ctx, 80, 50), "right half drawn");
        assert!(!painted(&ctx, 20, 50), "left half left blank");
        ctx.elliptical_arc(50.0, 50.0, 20.0, 10.0, 270.0, 90.0, 4.0, Color::BLACK);
        assert!(painted(&ctx, 70, 50), "elliptical arc: right half drawn");
        assert!(!painted(&ctx, 30, 50), "elliptical arc: left half left blank");
    }
}
