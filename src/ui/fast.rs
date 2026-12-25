//! A canvas that draws the common shapes itself and hands the rest to the SDK rasteriser.

use std::sync::Mutex;

use goodlookindri_shell::raster::Framebuffer;
use openplugin::core::editor::DamageRect;
use openplugin::core::Frame;
use openplugin::dri::goodlookindri::color::Color;
use openplugin::dri::goodlookindri::scene::{Cmd, FontId, Point, Rect, Scene};
use openplugin::dri::goodlookindri::{draw, hardware};
use openplugin::dri::DrawList;

/// GoodLookin DRI's knob scale and device scale are process-wide; one canvas paints at a time.
static PAINT: Mutex<()> = Mutex::new(());

/// One window at a time, from setting the display scale to the end of its frame.
pub static SCENE: Mutex<()> = Mutex::new(());

/// A rectangle in device pixels, `x0..x1` by `y0..y1`.
type PixelRect = (usize, usize, usize, usize);

const MAX_PIXEL_RECTS: usize = 6;
const FULL_SHARE: f64 = 0.6;
const CLIP_SLACK: f32 = 0.01;
const MAX_PIXELS: f32 = 64.0 * 1024.0 * 1024.0;
// Coverage is rounded to 1 or 0 once distance passes 0.5; this margin keeps fast paths away from that edge.
const AA_GUARD: f64 = 0.05;
const EXACT: f32 = 4_194_304.0;
// The fast span arithmetic runs in f64; keep its coordinates well inside f32's exact quarter-pixel range.
const LIMIT: f32 = 16_384.0;

/// A reusable drawing surface of a size in points; a drop-in for the SDK's `SceneCanvas`.
pub struct Canvas {
    width: f32,
    height: f32,
    list: DrawList,
    fb: Framebuffer,
    background: Color,
    layer: Vec<u32>,
    layer_for: Option<(u64, usize, usize, u32)>,
    layered: bool,
    ring: Vec<(usize, u32)>,
}

impl Canvas {
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            width: width.max(1.0),
            height: height.max(1.0),
            list: DrawList::new(),
            fb: Framebuffer::new(1, 1),
            background: Color(0xff10_1214),
            layer: Vec::new(),
            layer_for: None,
            layered: false,
            ring: Vec::new(),
        }
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        let (width, height) = (width.max(1.0), height.max(1.0));
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.layer_for = None;
        }
    }

    pub fn frame_damaged(
        &mut self,
        scale: f32,
        key: u64,
        layer: impl FnOnce(&mut DrawList),
        paint: impl FnOnce(&mut DrawList),
        damage: Option<&[DamageRect]>,
    ) -> Frame<'_> {
        let _paint = PAINT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (scale, w, h) = self.begin(scale);
        let wanted = (key, w, h, scale.to_bits());
        let layer_ready = self.layer_for == Some(wanted);
        let partial = match damage {
            Some(rects) if layer_ready && self.layered => pixel_rects(rects, scale, w, h),
            _ => None,
        };
        if let Some(rects) = &partial {
            if rects.is_empty() {
                return Frame::new(&self.fb.pixels, w, h);
            }
        } else if !layer_ready {
            self.layered = false;
            self.fb.clear(self.background);
            self.list.clear();
            layer(&mut self.list);
            replay_fb(&mut self.fb, self.list.scene(), scale, None);
            self.layer.clear();
            self.layer.extend_from_slice(&self.fb.pixels);
            self.layer_for = Some(wanted);
        } else {
            self.fb.pixels.copy_from_slice(&self.layer);
        }
        self.list.clear();
        paint(&mut self.list);
        match partial {
            None => replay_fb(&mut self.fb, self.list.scene(), scale, None),
            Some(rects) => self.replay_in(&rects, scale),
        }
        self.layered = true;
        Frame::new(&self.fb.pixels, w, h)
    }

    /// Restore the layer under each rectangle and replay the list inside it.
    fn replay_in(&mut self, rects: &[PixelRect], scale: f32) {
        let Self { fb, list, layer, ring, .. } = self;
        let width = fb.width;
        let height = fb.height;
        for r in rects {
            let &(x0, y0, x1, y1) = r;
            for y in y0..y1 {
                let row = y * width;
                fb.pixels[row + x0..row + x1].copy_from_slice(&layer[row + x0..row + x1]);
            }
            // The clip reaches a hair past the rectangle, so the ring of pixels around it can
            // pick up a trace of paint. Put the ring back exactly as it was.
            ring.clear();
            let (rx0, ry0) = (x0.saturating_sub(1), y0.saturating_sub(1));
            let (rx1, ry1) = ((x1 + 1).min(width), (y1 + 1).min(height));
            for y in ry0..ry1 {
                for x in rx0..rx1 {
                    if x < x0 || x >= x1 || y < y0 || y >= y1 {
                        ring.push((y * width + x, fb.pixels[y * width + x]));
                    }
                }
            }
            let rect = Rect::new(
                (x0 as f32 - CLIP_SLACK) / scale,
                (y0 as f32 - CLIP_SLACK) / scale,
                ((x1 - x0) as f32 + 2.0 * CLIP_SLACK) / scale,
                ((y1 - y0) as f32 + 2.0 * CLIP_SLACK) / scale,
            );
            replay_fb(fb, list.scene(), scale, Some((rect, 0.0)));
            for &(i, v) in ring.iter() {
                fb.pixels[i] = v;
            }
        }
    }

    /// Clamp the scale, tell GoodLookin DRI about it, and size the framebuffer.
    fn begin(&mut self, scale: f32) -> (f32, usize, usize) {
        let scale = capped_scale(scale, self.width, self.height);
        draw::set_knob_scale(scale);
        hardware::set_device_scale(scale);
        let w = (self.width * scale).round().max(1.0) as usize;
        let h = (self.height * scale).round().max(1.0) as usize;
        if self.fb.width != w || self.fb.height != h {
            self.fb = Framebuffer::new(w, h);
        }
        (scale, w, h)
    }
}

/// The scale a frame is drawn at: 1 to 4, lowered for a design too large for `MAX_PIXELS`.
fn capped_scale(scale: f32, width: f32, height: f32) -> f32 {
    let scale = if scale.is_finite() { scale.clamp(0.25, 4.0) } else { 2.0 };
    scale.min((MAX_PIXELS / (width * height).max(1.0)).sqrt())
}

/// `damage` in device pixels: rounded outwards, cut to the frame, merged where
/// they touch. `None` when a full repaint is the better choice.
fn pixel_rects(damage: &[DamageRect], scale: f32, width: usize, height: usize) -> Option<Vec<PixelRect>> {
    let mut out: Vec<PixelRect> = Vec::new();
    for d in damage {
        if !d.is_finite() {
            return None;
        }
        let x0 = (d.x * scale).floor().clamp(0.0, width as f32) as usize;
        let y0 = (d.y * scale).floor().clamp(0.0, height as f32) as usize;
        let x1 = ((d.x + d.w) * scale).ceil().clamp(0.0, width as f32) as usize;
        let y1 = ((d.y + d.h) * scale).ceil().clamp(0.0, height as f32) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let mut r = (x0, y0, x1, y1);
        while let Some(i) = out.iter().position(|o| r.0 <= o.2 && o.0 <= r.2 && r.1 <= o.3 && o.1 <= r.3) {
            let o = out.swap_remove(i);
            r = (r.0.min(o.0), r.1.min(o.1), r.2.max(o.2), r.3.max(o.3));
        }
        out.push(r);
    }
    let area: usize = out.iter().map(|r| (r.2 - r.0) * (r.3 - r.1)).sum();
    if out.len() > MAX_PIXEL_RECTS || area as f64 > FULL_SHARE * (width * height) as f64 {
        return None;
    }
    // A stable order, so the same damage always paints the same way.
    out.sort_unstable();
    Some(out)
}

#[derive(Clone, Copy)]
struct Clip {
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    r: f32,
}

enum Fill {
    Solid(Color),
    Grad { top: Color, bottom: Color, vertical: bool, bx: f32, by: f32, inv_v: f32, inv_d: f32 },
}

impl Fill {
    fn grad(top: Color, bottom: Color, vertical: bool, bx: f32, by: f32, bw: f32, bh: f32) -> Fill {
        if top == bottom {
            return Fill::Solid(top);
        }
        Fill::Grad { top, bottom, vertical, bx, by, inv_v: 1.0 / bh.max(1e-3), inv_d: 1.0 / (bw + bh).max(1e-3) }
    }
    fn at(&self, x: f32, y: f32) -> Color {
        match self {
            Fill::Solid(c) => *c,
            Fill::Grad { top, bottom, vertical, bx, by, inv_v, inv_d } => {
                let t = if *vertical { (y - by) * inv_v } else { ((x - bx) + (y - by)) * inv_d };
                top.mix(*bottom, t)
            }
        }
    }
}

fn make_clip(rect: Rect, radius: f32, s: f32) -> Clip {
    Clip { cx: (rect.x + rect.w * 0.5) * s, cy: (rect.y + rect.h * 0.5) * s, hx: rect.w * 0.5 * s, hy: rect.h * 0.5 * s, r: radius * s }
}

/// Replays a scene: the fill, outline, line and arc loops are drawn here, everything else
/// goes to the SDK's own `Framebuffer::replay`, in order.
fn replay_fb(fb: &mut Framebuffer, scene: &Scene, scale: f32, initial: Option<(Rect, f32)>) {
    let mut clips: Vec<Clip> = Vec::new();
    let mut sources: Vec<(Rect, f32)> = Vec::new();
    let mut font = FontId::DEFAULT;
    let mut pending: Vec<Cmd> = Vec::new();
    let mut scratch: Vec<Cmd> = Vec::new();
    if let Some((rect, radius)) = initial {
        clips.push(make_clip(rect, radius, scale));
        sources.push((rect, radius));
    }
    for cmd in &scene.cmds {
        match cmd {
            Cmd::ClipRound { rect, radius } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                clips.push(make_clip(*rect, *radius, scale));
                sources.push((*rect, *radius));
            }
            Cmd::PopClip => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !clips.is_empty() {
                    clips.pop();
                    sources.pop();
                }
            }
            Cmd::Font(f) => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                font = *f;
            }
            Cmd::FillEllipse { rect, top, bottom, diagonal } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !fill_ellipse(fb, &clips, *rect, *top, *bottom, *diagonal, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::StrokeEllipse { rect, color, width } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !stroke_ellipse(fb, &clips, *rect, *color, *width, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::FillRoundRect { rect, radius, top, bottom, vertical } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !fill_round_rect(fb, &clips, *rect, *radius, *top, *bottom, *vertical, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::StrokeRoundRect { rect, radius, color, width } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !stroke_round_rect(fb, &clips, *rect, *radius, *color, *width, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::FillRect { rect, top, bottom, vertical } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !fill_rect(fb, &clips, *rect, *top, *bottom, *vertical, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::Line { a, b, color, width } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !line(fb, &clips, *a, *b, *color, *width, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::StrokePoly { pts, color, width, closed } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !stroke_poly(fb, &clips, pts, *color, *width, *closed, scale) {
                    pending.push(cmd.clone());
                }
            }
            Cmd::StrokeArc { center, radius, from, to, color, width } => {
                flush(fb, &mut scratch, &mut pending, &sources, font, scale);
                if !stroke_arc(fb, &clips, *center, *radius, *from, *to, *color, *width, scale) {
                    pending.push(cmd.clone());
                }
            }
            _ => pending.push(cmd.clone()),
        }
    }
    flush(fb, &mut scratch, &mut pending, &sources, font, scale);
}

/// Replay the commands we do not draw ourselves, with the clips and font in force.
fn flush(fb: &mut Framebuffer, scratch: &mut Vec<Cmd>, pending: &mut Vec<Cmd>, sources: &[(Rect, f32)], font: FontId, scale: f32) {
    if pending.is_empty() {
        return;
    }
    scratch.clear();
    for &(rect, radius) in sources {
        scratch.push(Cmd::ClipRound { rect, radius });
    }
    if font != FontId::DEFAULT {
        scratch.push(Cmd::Font(font));
    }
    scratch.append(pending);
    let scene = Scene { cmds: std::mem::take(scratch) };
    fb.replay(&scene, scale);
    *scratch = scene.cmds;
}

#[inline]
fn safe(v: f32) -> bool {
    v.abs() <= LIMIT
}

fn clips_safe(clips: &[Clip]) -> bool {
    clips.iter().all(|c| safe(c.cx) && safe(c.cy) && safe(c.hx) && safe(c.hy) && safe(c.r))
}

#[allow(clippy::too_many_arguments)]
fn fill_ellipse(fb: &mut Framebuffer, clips: &[Clip], rect: Rect, top: Color, bottom: Color, diagonal: bool, s: f32) -> bool {
    let (x, y, w, h) = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
    if !(safe(x) && safe(y) && safe(w) && safe(h) && safe(x + w) && safe(y + h) && clips_safe(clips)) {
        return false;
    }
    let fill = Fill::grad(top, bottom, !diagonal, x, y, w, h);
    let (cx, cy, a, b) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
    draw_convex(fb, clips, [x, y, x + w, y + h], |px, py| sd_ellipse(px, py, cx, cy, a, b), None, &fill);
    true
}

#[allow(clippy::too_many_arguments)]
fn fill_round_rect(fb: &mut Framebuffer, clips: &[Clip], rect: Rect, radius: f32, top: Color, bottom: Color, vertical: bool, s: f32) -> bool {
    let (x, y, w, h) = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
    let r = radius * s;
    if !(safe(x) && safe(y) && safe(w) && safe(h) && safe(x + w) && safe(y + h) && safe(r) && clips_safe(clips)) {
        return false;
    }
    let fill = Fill::grad(top, bottom, vertical, x, y, w, h);
    let (cx, cy, hx, hy) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
    draw_convex(fb, clips, [x, y, x + w, y + h], |px, py| sd_round(px, py, cx, cy, hx, hy, r), Some(Clip { cx, cy, hx, hy, r }), &fill);
    true
}

fn fill_rect(fb: &mut Framebuffer, clips: &[Clip], rect: Rect, top: Color, bottom: Color, vertical: bool, s: f32) -> bool {
    let (x, y, w, h) = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
    if !(safe(x) && safe(y) && safe(w) && safe(h) && safe(x + w) && safe(y + h) && clips_safe(clips)) {
        return false;
    }
    if top == bottom && fill_solid_rect(fb, clips, x, y, w, h, top) {
        return true;
    }
    let fill = Fill::grad(top, bottom, vertical, x, y, w, h);
    let (cx, cy, hx, hy) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
    draw_convex(fb, clips, [x, y, x + w, y + h], |px, py| sd_round(px, py, cx, cy, hx, hy, 0.0), Some(Clip { cx, cy, hx, hy, r: 0.0 }), &fill);
    true
}

/// A solid rectangle: the columns and rows whose coverage can be nonzero are found once, the
/// fully covered inside is filled in runs and only the partly covered edge pixels are blended.
/// Returns false when clips do not cover the whole area with full coverage; the general path
/// handles those.
fn fill_solid_rect(fb: &mut Framebuffer, clips: &[Clip], x: f32, y: f32, w: f32, h: f32, color: Color) -> bool {
    let (cx, cy, hx, hy) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
    let (x0, y0, x1, y1) = if clips.is_empty() {
        let lo = |v: f32| ((v as i64) - 1).max(0) as usize;
        let hi = |v: f32| ((v.ceil() as i64) + 1).max(0) as usize;
        (lo(x), lo(y), hi(x + w).min(fb.width), hi(y + h).min(fb.height))
    } else {
        area(clips, [x, y, x + w, y + h], fb.width, fb.height)
    };
    if x0 >= x1 || y0 >= y1 {
        return true;
    }
    let qx = |col: usize| ((col as f32 + 0.5) - cx).abs() - hx;
    let qy = |row: usize| ((row as f32 + 0.5) - cy).abs() - hy;
    let cov = |q: f32| (0.5 - q).clamp(0.0, 1.0);
    let dist = |qx: f32, qy: f32| {
        let (ox, oy) = (qx.max(0.0), qy.max(0.0));
        (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0)
    };
    // Exact integer extents have exact zero-coverage neighbours and fully covered columns/rows.
    let xi = x as i64;
    let wi = w as i64;
    let yi = y as i64;
    let hi = h as i64;
    let (mut pa, mut pb) = (x0, x1);
    let (fa, fb_col);
    if w >= 0.0 && xi as f32 == x && wi as f32 == w {
        let a = xi.clamp(0, fb.width as i64) as usize;
        let b = (xi + wi).clamp(0, fb.width as i64) as usize;
        if a >= b {
            return true;
        }
        pa = a;
        pb = b;
        fa = a;
        fb_col = b;
    } else {
        // Skip a neighbour only when its coverage is exactly zero; the full ones are a range inside.
        let mut ca;
        loop {
            if pa >= pb {
                return true;
            }
            ca = cov(qx(pa));
            if ca != 0.0 {
                break;
            }
            pa += 1;
        }
        let mut cb;
        loop {
            if pb - 1 == pa {
                cb = ca;
                break;
            }
            cb = cov(qx(pb - 1));
            if cb != 0.0 {
                break;
            }
            pb -= 1;
        }
        let (mut a, mut b) = (pa, pb);
        if ca < 1.0 {
            a += 1;
            while a < pb && cov(qx(a)) < 1.0 {
                a += 1;
            }
        }
        if cb < 1.0 {
            b -= 1;
            while b > a && cov(qx(b - 1)) < 1.0 {
                b -= 1;
            }
        }
        if a > b {
            b = a;
        }
        fa = a;
        fb_col = b;
    }
    let (mut qa, mut qb) = (y0, y1);
    let (ra, rb);
    let (mut qy_a, mut qy_b) = (0.0, 0.0);
    if h >= 0.0 && yi as f32 == y && hi as f32 == h {
        let a = yi.clamp(0, fb.height as i64) as usize;
        let b = (yi + hi).clamp(0, fb.height as i64) as usize;
        if a >= b {
            return true;
        }
        qa = a;
        qb = b;
        ra = a;
        rb = b;
    } else {
        loop {
            if qa >= qb {
                return true;
            }
            let q = qy(qa);
            if q < 0.5 {
                qy_a = q;
                break;
            }
            qa += 1;
        }
        loop {
            if qb - 1 == qa {
                qy_b = qy_a;
                break;
            }
            let q = qy(qb - 1);
            if q < 0.5 {
                qy_b = q;
                break;
            }
            qb -= 1;
        }
        let (mut a, mut b) = (qa, qb);
        if qy_a > -0.5 {
            a += 1;
            while a < qb && qy(a) > -0.5 {
                a += 1;
            }
        }
        if qy_b > -0.5 {
            b -= 1;
            while b > a && qy(b - 1) > -0.5 {
                b -= 1;
            }
        }
        if a > b {
            b = a;
        }
        ra = a;
        rb = b;
    }
    if !clips.is_empty() && !clips_cover(clips, pa, qa, pb, qb) {
        return false;
    }
    let width = fb.width;
    let edge = |line: &mut [u32], col: usize, qy: f32| {
        let qx = ((col as f32 + 0.5) - cx).abs() - hx;
        let c = cov(dist(qx, qy));
        if c > 0.0 {
            blend(&mut line[col], color, c);
        }
    };
    let side = |line: &mut [u32], col: usize| {
        let qx = ((col as f32 + 0.5) - cx).abs() - hx;
        let c = cov(qx);
        if c > 0.0 {
            blend(&mut line[col], color, c);
        }
    };
    for row in qa..ra {
        let line = &mut fb.pixels[row * width..];
        let qy = if row == qa { qy_a } else { qy(row) };
        for col in pa..pb {
            edge(line, col, qy);
        }
    }
    if pa < fa || fb_col < pb {
        for row in ra..rb {
            let line = &mut fb.pixels[row * width..];
            for col in pa..fa {
                side(line, col);
            }
            solid(&mut line[fa..fb_col], color);
            for col in fb_col..pb {
                side(line, col);
            }
        }
    } else {
        for row in ra..rb {
            solid(&mut fb.pixels[row * width + fa..row * width + fb_col], color);
        }
    }
    for row in rb..qb {
        let line = &mut fb.pixels[row * width..];
        let qy = if row == qb - 1 { qy_b } else { qy(row) };
        // Full-x columns on a partial row share one distance: qx <= -0.5 leaves only qy.
        let mid = if fa < fb_col { cov(qy) } else { 0.0 };
        for col in pa..fa {
            edge(line, col, qy);
        }
        if mid > 0.0 {
            for p in &mut line[fa..fb_col] {
                blend(p, color, mid);
            }
        }
        for col in fb_col..pb {
            edge(line, col, qy);
        }
    }
    true
}

fn stroke_ellipse(fb: &mut Framebuffer, clips: &[Clip], rect: Rect, color: Color, width: f32, s: f32) -> bool {
    let (x, y, w, h) = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
    let hw = (width * s).max(1.0) * 0.5;
    if !(safe(x) && safe(y) && safe(w) && safe(h) && safe(x + w) && safe(y + h) && safe(hw) && clips_safe(clips)) {
        return false;
    }
    let (cx, cy, a, b) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
    draw_ring(fb, clips, [x - hw, y - hw, x + w + hw, y + h + hw], |px, py| sd_ellipse(px, py, cx, cy, a, b), hw, color);
    true
}

#[allow(clippy::too_many_arguments)]
fn stroke_round_rect(fb: &mut Framebuffer, clips: &[Clip], rect: Rect, radius: f32, color: Color, width: f32, s: f32) -> bool {
    let (x, y, w, h) = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
    let hw = (width * s).max(1.0) * 0.5;
    let r = radius * s;
    if !(safe(x) && safe(y) && safe(w) && safe(h) && safe(x + w) && safe(y + h) && safe(r) && safe(hw) && clips_safe(clips)) {
        return false;
    }
    let (cx, cy, hx, hy) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
    draw_ring(fb, clips, [x - hw, y - hw, x + w + hw, y + h + hw], |px, py| sd_round(px, py, cx, cy, hx, hy, r), hw, color);
    true
}

fn line(fb: &mut Framebuffer, clips: &[Clip], a: Point, b: Point, color: Color, width: f32, s: f32) -> bool {
    let (a, b) = (a.mul(s), b.mul(s));
    let hw = (width * s).max(1.0) * 0.5;
    if !(safe(a.x) && safe(a.y) && safe(b.x) && safe(b.y) && safe(hw) && clips_safe(clips)) {
        return false;
    }
    paint_line(fb, clips, a, b, hw, color);
    true
}

fn stroke_poly(fb: &mut Framebuffer, clips: &[Clip], pts: &[Point], color: Color, width: f32, closed: bool, s: f32) -> bool {
    if pts.len() < 2 {
        return true;
    }
    let pts: Vec<Point> = pts.iter().map(|p| p.mul(s)).collect();
    let hw = (width * s).max(1.0) * 0.5;
    if !(safe(hw) && clips_safe(clips) && pts.iter().all(|p| safe(p.x) && safe(p.y))) {
        return false;
    }
    paint_polyline(fb, clips, &pts, closed, hw, color);
    true
}

#[allow(clippy::too_many_arguments)]
fn stroke_arc(fb: &mut Framebuffer, clips: &[Clip], center: Point, radius: f32, from: f32, to: f32, color: Color, width: f32, s: f32) -> bool {
    let (c, r) = (center.mul(s), radius * s);
    let steps = (((to - from).abs() * r / 2.0).ceil() as usize).clamp(4, 512);
    let pts: Vec<Point> = (0..=steps)
        .map(|i| {
            let a = from + (to - from) * i as f32 / steps as f32;
            Point::new(c.x + r * a.cos(), c.y + r * a.sin())
        })
        .collect();
    let hw = (width * s).max(1.0) * 0.5;
    if !(safe(hw) && clips_safe(clips) && pts.iter().all(|p| safe(p.x) && safe(p.y))) {
        return false;
    }
    paint_polyline(fb, clips, &pts, false, hw, color);
    true
}

/// A rounded rectangle or ellipse filled with `fill`: only the partial pixels along a row
/// are measured, and the fully covered inside is filled as a run. Rows half a pixel or more
/// inside the straight sides share the same ends.
fn draw_convex<D: Fn(f32, f32) -> f32>(fb: &mut Framebuffer, clips: &[Clip], bb: [f32; 4], dist: D, round: Option<Clip>, fill: &Fill) {
    let (x0, y0, x1, y1) = area(clips, bb, fb.width, fb.height);
    let deep = |c: &Clip, py: f32| (py - c.cy).abs() - (c.hy - c.r.min(c.hx).min(c.hy).max(0.0)) <= -0.5;
    let mut ends: Vec<(usize, f32)> = Vec::new();
    let mut kept: Option<(usize, usize)> = None;
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row = &mut fb.pixels[y * fb.width + x0..y * fb.width + x1];
        let same = round.as_ref().is_some_and(|r| deep(r, py)) && clips.iter().all(|c| deep(c, py));
        let (a, b) = match kept {
            Some(ab) if same => ab,
            _ => {
                ends.clear();
                let mut edge = |i: usize| {
                    let px = (x0 + i) as f32 + 0.5;
                    let cov = (0.5 - dist(px, py)).clamp(0.0, 1.0) * clip_coverage(clips, px, py);
                    if cov > 0.0 && cov < 1.0 {
                        ends.push((i, cov));
                    }
                    cov >= 1.0
                };
                let (mut a, mut b) = (0, x1 - x0);
                while a < b && !edge(a) {
                    a += 1;
                }
                while b > a && !edge(b - 1) {
                    b -= 1;
                }
                kept = same.then_some((a, b));
                (a, b)
            }
        };
        for &(i, cov) in &ends {
            blend(&mut row[i], fill.at((x0 + i) as f32 + 0.5, py), cov);
        }
        match fill {
            Fill::Grad { vertical: false, .. } => {
                for (i, p) in row[a..b].iter_mut().enumerate() {
                    blend(p, fill.at((x0 + a + i) as f32 + 0.5, py), 1.0);
                }
            }
            _ => solid(&mut row[a..b], fill.at(0.0, py)),
        }
    }
}

/// The outline of such a shape: the inside beyond the pen is skipped.
fn draw_ring<D: Fn(f32, f32) -> f32>(fb: &mut Framebuffer, clips: &[Clip], bb: [f32; 4], dist: D, hw: f32, col: Color) {
    let (x0, y0, x1, y1) = area(clips, bb, fb.width, fb.height);
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row = &mut fb.pixels[y * fb.width + x0..y * fb.width + x1];
        let mut edge = |i: usize| {
            let px = (x0 + i) as f32 + 0.5;
            let d = dist(px, py);
            let shape = (0.5 - (d.abs() - hw)).clamp(0.0, 1.0);
            if shape > 0.0 {
                let cov = shape * clip_coverage(clips, px, py);
                if cov > 0.0 {
                    blend(&mut row[i], col, cov);
                }
            }
            shape <= 0.0 && d < 0.0
        };
        let (mut a, mut b) = (0, x1 - x0);
        while a < b && !edge(a) {
            a += 1;
        }
        while b > a && !edge(b - 1) {
            b -= 1;
        }
    }
}

fn paint_line(fb: &mut Framebuffer, clips: &[Clip], a: Point, b: Point, hw: f32, color: Color) {
    let bb = bounds(&[a, b]);
    let bx = [bb[0] - hw, bb[1] - hw, bb[2] + hw, bb[3] + hw];
    let (x0, y0, x1, y1) = area(clips, bx, fb.width, fb.height);
    // In a box a few pixels wide, measuring every pixel costs less than the row spans below.
    if x1 - x0 <= 8 {
        draw_plain(fb, clips, x0, y0, x1, y1, |px, py| seg_dist(px, py, a, b) - hw, &Fill::Solid(color));
        return;
    }
    let no_clip = clips_cover(clips, x0, y0, x1, y1);
    let (ax, ay, ex, ey) = (a.x as f64, a.y as f64, b.x as f64, b.y as f64);
    let r_out = hw as f64 + 0.5 + AA_GUARD;
    let r_full = hw as f64 - 0.5 - AA_GUARD;
    for yy in y0..y1 {
        let py = yy as f32 + 0.5;
        let pyf = py as f64;
        let Some((olo, ohi)) = capsule_row_span(ax, ay, ex, ey, r_out, pyf) else {
            continue;
        };
        let Some((xl, xh)) = int_x_range(olo - 0.01, ohi + 0.01, x0, x1) else {
            continue;
        };
        let full = if r_full > 0.0 {
            capsule_row_span(ax, ay, ex, ey, r_full, pyf).and_then(|(flo, fhi)| int_x_range(flo + 0.01, fhi - 0.01, xl, xh + 1))
        } else {
            None
        };
        let (il, ih) = full.unwrap_or((usize::MAX, 0));
        for xx in xl..=xh {
            let px = xx as f32 + 0.5;
            if xx >= il && xx <= ih {
                paint_solid(fb, clips, no_clip, xx, yy, 1.0, color);
            } else {
                let cov = (0.5 - (seg_dist(px, py, a, b) - hw)).clamp(0.0, 1.0);
                if cov > 0.0 {
                    paint_solid(fb, clips, no_clip, xx, yy, cov, color);
                }
            }
        }
    }
}

/// Each segment is measured only at the pixels it can reach, a subset of what `poly_dist` measures.
fn paint_polyline(fb: &mut Framebuffer, clips: &[Clip], pts: &[Point], closed: bool, hw: f32, color: Color) {
    let bb = bounds(pts);
    let bx = [bb[0] - hw, bb[1] - hw, bb[2] + hw, bb[3] + hw];
    let (x0, y0, x1, y1) = area(clips, bx, fb.width, fb.height);
    let no_clip = clips_cover(clips, x0, y0, x1, y1);
    let reach = hw as f64 + 0.5 + AA_GUARD;
    let last = if closed { pts.len() } else { pts.len() - 1 };
    let mut near = vec![f32::MAX; x1.saturating_sub(x0)];
    for yy in y0..y1 {
        let py = yy as f32 + 0.5;
        let pyf = py as f64;
        let (mut lo, mut hi) = (x1, x0);
        for i in 0..last {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            if pyf < a.y.min(b.y) as f64 - reach || pyf > a.y.max(b.y) as f64 + reach {
                continue;
            }
            let Some((l, h)) = capsule_row_span(a.x as f64, a.y as f64, b.x as f64, b.y as f64, reach, pyf) else {
                continue;
            };
            let Some((l, h)) = int_x_range(l - 0.01, h + 0.01, x0, x1) else {
                continue;
            };
            for xx in l..=h {
                near[xx - x0] = near[xx - x0].min(seg_dist(xx as f32 + 0.5, py, a, b));
            }
            (lo, hi) = (lo.min(l), hi.max(h + 1));
        }
        for xx in lo..hi {
            let cov = (0.5 - (std::mem::replace(&mut near[xx - x0], f32::MAX) - hw)).clamp(0.0, 1.0);
            if cov > 0.0 {
                paint_solid(fb, clips, no_clip, xx, yy, cov, color);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_plain<D: Fn(f32, f32) -> f32>(fb: &mut Framebuffer, clips: &[Clip], x0: usize, y0: usize, x1: usize, y1: usize, dist: D, fill: &Fill) {
    for y in y0..y1 {
        let py = y as f32 + 0.5;
        for x in x0..x1 {
            let px = x as f32 + 0.5;
            let cov = (0.5 - dist(px, py)).clamp(0.0, 1.0) * clip_coverage(clips, px, py);
            if cov <= 0.0 {
                continue;
            }
            blend(&mut fb.pixels[y * fb.width + x], fill.at(px, py), cov);
        }
    }
}

#[inline]
fn paint_solid(fb: &mut Framebuffer, clips: &[Clip], no_clip: bool, x: usize, y: usize, cov: f32, col: Color) {
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let cc = clip_factor(clips, no_clip, px, py);
    let cov = cov * cc;
    if cov <= 0.0 {
        return;
    }
    let dst = &mut fb.pixels[y * fb.width + x];
    if cov == 1.0 && col.a() == 255 {
        *dst = col.0 & 0x00ff_ffff;
    } else {
        blend(dst, col, cov);
    }
}

#[inline]
fn clip_factor(clips: &[Clip], no_clip: bool, px: f32, py: f32) -> f32 {
    if no_clip {
        return 1.0;
    }
    let margin = 0.5 + AA_GUARD as f32;
    let mut inside = true;
    for c in clips {
        let (dx, dy) = ((px - c.cx).abs(), (py - c.cy).abs());
        if dx >= c.hx + margin || dy >= c.hy + margin {
            return 0.0;
        }
        let r = c.r.min(c.hx).min(c.hy).max(0.0);
        if dx > c.hx - r - margin || dy > c.hy - r - margin {
            inside = false;
        }
    }
    if inside { 1.0 } else { clip_coverage(clips, px, py) }
}

fn clips_cover(clips: &[Clip], x0: usize, y0: usize, x1: usize, y1: usize) -> bool {
    if clips.is_empty() || x0 >= x1 || y0 >= y1 {
        return true;
    }
    let (l, t, r, b) = (x0 as f32 + 0.5, y0 as f32 + 0.5, x1 as f32 - 0.5, y1 as f32 - 0.5);
    clips.iter().all(|c| {
        let ok = |px, py| sd_round(px, py, c.cx, c.cy, c.hx, c.hy, c.r) <= -0.5 - AA_GUARD as f32;
        ok(l, t) && ok(r, t) && ok(l, b) && ok(r, b)
    })
}

/// The pixels a shape with the box `bb` can touch: one pixel wider, cut to the frame and the clips.
fn area(clips: &[Clip], bb: [f32; 4], width: usize, height: usize) -> PixelRect {
    let (cx0, cy0, cx1, cy1) = clip_box(clips, width, height);
    let lo = |v: f32| ((v.floor() as i64) - 1).max(0) as usize;
    let hi = |v: f32| ((v.ceil() as i64) + 1).max(0) as usize;
    let (x0, y0, x1, y1) = (lo(bb[0]).max(cx0), lo(bb[1]).max(cy0), hi(bb[2]).min(cx1), hi(bb[3]).min(cy1));
    if x0 < x1 && y0 < y1 {
        (x0, y0, x1, y1)
    } else {
        (0, 0, 0, 0)
    }
}

/// The pixels the clips can leave visible, one pixel wider, cut to the frame.
fn clip_box(clips: &[Clip], width: usize, height: usize) -> PixelRect {
    clips.iter().fold((0, 0, width, height), |(x0, y0, x1, y1), c| {
        if ![c.cx, c.cy, c.hx, c.hy].iter().all(|v| v.abs() <= EXACT) {
            return (x0, y0, x1, y1);
        }
        let lo = |v: f32| ((v.floor() as i64) - 1).max(0) as usize;
        let hi = |v: f32| ((v.ceil() as i64) + 1).max(0) as usize;
        (x0.max(lo(c.cx - c.hx)), y0.max(lo(c.cy - c.hy)), x1.min(hi(c.cx + c.hx)), y1.min(hi(c.cy + c.hy)))
    })
}

fn int_x_range(lo_px: f64, hi_px: f64, x0: usize, x1: usize) -> Option<(usize, usize)> {
    if hi_px < lo_px || x1 <= x0 {
        return None;
    }
    let lo = ((lo_px - 0.5).ceil() as i64).max(x0 as i64);
    let hi = ((hi_px - 0.5).floor() as i64).min(x1 as i64 - 1);
    (lo <= hi).then_some((lo as usize, hi as usize))
}

fn capsule_row_span(ax: f64, ay: f64, bx: f64, by: f64, r: f64, py: f64) -> Option<(f64, f64)> {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for (cx, cy) in [(ax, ay), (bx, by)] {
        let dy = py - cy;
        if dy.abs() <= r {
            let dx = (r * r - dy * dy).max(0.0).sqrt();
            lo = lo.min(cx - dx);
            hi = hi.max(cx + dx);
        }
    }
    let (vx, vy) = (bx - ax, by - ay);
    let l = (vx * vx + vy * vy).sqrt();
    if l > 0.0 && vy != 0.0 {
        let (nx, ny) = (-vy / l, vx / l);
        for sign in [1.0f64, -1.0] {
            let t = (py - ay - sign * r * ny) / vy;
            if (0.0..=1.0).contains(&t) {
                let x = ax + t * vx + sign * r * nx;
                lo = lo.min(x);
                hi = hi.max(x);
            }
        }
    }
    (lo <= hi).then_some((lo, hi))
}

fn sd_round(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let r = r.min(hx).min(hy).max(0.0);
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let (ox, oy) = (qx.max(0.0), qy.max(0.0));
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn sd_ellipse(px: f32, py: f32, cx: f32, cy: f32, a: f32, b: f32) -> f32 {
    let (a, b) = (a.max(1e-3), b.max(1e-3));
    let (dx, dy) = ((px - cx) / a, (py - cy) / b);
    ((dx * dx + dy * dy).sqrt() - 1.0) * a.min(b)
}

fn seg_dist(px: f32, py: f32, a: Point, b: Point) -> f32 {
    let (vx, vy) = (b.x - a.x, b.y - a.y);
    let (wx, wy) = (px - a.x, py - a.y);
    let l2 = vx * vx + vy * vy;
    let t = if l2 > 0.0 { ((wx * vx + wy * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
    let (dx, dy) = (wx - vx * t, wy - vy * t);
    (dx * dx + dy * dy).sqrt()
}

fn bounds(pts: &[Point]) -> [f32; 4] {
    let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    for p in pts {
        b = [b[0].min(p.x), b[1].min(p.y), b[2].max(p.x), b[3].max(p.y)];
    }
    b
}

/// Product of the coverage of every active clip at a point.
fn clip_coverage(clips: &[Clip], px: f32, py: f32) -> f32 {
    let mut cov = 1.0;
    for c in clips {
        cov *= (0.5 - sd_round(px, py, c.cx, c.cy, c.hx, c.hy, c.r)).clamp(0.0, 1.0);
        if cov <= 0.0 {
            break;
        }
    }
    cov
}

/// Source-over blend of `col` at `cov` into one opaque pixel.
fn blend(dst: &mut u32, col: Color, cov: f32) {
    let a = col.alpha_f() * cov;
    if a <= 0.0 {
        return;
    }
    let mix = |s: u8, d: u32| (d as f32 + (s as f32 - d as f32) * a).round() as u32;
    let (dr, dg, db) = ((*dst >> 16) & 255, (*dst >> 8) & 255, *dst & 255);
    *dst = (mix(col.r(), dr) << 16) | (mix(col.g(), dg) << 8) | mix(col.b(), db);
}

/// [`blend`] at full coverage over a run of pixels.
fn solid(row: &mut [u32], col: Color) {
    let a = col.alpha_f() * 1.0;
    if a <= 0.0 {
        return;
    }
    if a == 1.0 {
        return row.fill(col.0 & 0x00ff_ffff);
    }
    let (r, g, b) = (col.r() as f32, col.g() as f32, col.b() as f32);
    let mix = |s: f32, d: u32| (d as f32 + (s - d as f32) * a).round() as u32;
    for p in row {
        *p = (mix(r, (*p >> 16) & 255) << 16) | (mix(g, (*p >> 8) & 255) << 8) | mix(b, *p & 255);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openplugin::dri::SceneCanvas;

    fn layer() -> Scene {
        let mut s = Scene::new();
        s.fill_rect(Rect::new(0.0, 0.0, 180.0, 140.0), Color(0xff203040), Color(0xff102030), true);
        s.fill_round(Rect::new(8.0, 8.0, 120.0, 80.0), 9.0, Color(0xffd0a040), Color(0x80204060), true);
        s.stroke_round(Rect::new(8.0, 8.0, 120.0, 80.0), 9.0, Color(0xffe0e0e0), 2.5);
        s.fill_ellipse(Rect::new(20.0, 20.0, 60.0, 44.0), Color(0xff80c0ff), Color(0x40ff8040));
        s.stroke_ellipse(Rect::new(20.0, 20.0, 60.0, 44.0), Color(0xc0ffffff), 3.0);
        s.line(Point::new(10.0, 120.0), Point::new(170.0, 90.0), Color(0xff00ff80), 3.5);
        s.line(Point::new(10.0, 130.0), Point::new(170.0, 130.0), Color(0x80ffffff), 1.0);
        s.stroke_poly(vec![Point::new(12.0, 100.0), Point::new(50.0, 70.5), Point::new(90.0, 115.0), Point::new(140.0, 60.0)], Color(0xffa0c0e0), 2.0, true);
        s.stroke_arc(Point::new(120.0, 100.0), 26.0, -2.5, 1.2, Color(0xffc04080), 4.0);
        s.fill_poly(vec![Point::new(130.0, 20.0), Point::new(170.0, 35.0), Point::new(150.0, 60.0)], Color(0xff405060), Color(0xff8090a0));
        s.text(Point::new(16.0, 48.0), "Gain 12", Color(0xffffffff), 14.0, false);
        s.shadow_round(Rect::new(60.0, 40.0, 40.0, 24.0), 5.0, 2.0, Color(0x80000000));
        s.clip_round(Rect::new(4.0, 4.0, 160.0, 120.0), 6.0);
        s.fill_rect(Rect::new(0.0, 0.0, 180.0, 140.0), Color(0x2030ff00), Color(0x2030ff00), true);
        s.pop_clip();
        s
    }

    fn live(k: u32) -> Scene {
        let mut s = Scene::new();
        s.fill_rect(Rect::new(10.0 + k as f32, 10.0, 30.0, 12.0), Color(0x80ff0000), Color(0x80ff0000), true);
        s.text(Point::new(90.0, 110.0), format!("v{k}"), Color(0xff101010), 11.0, true);
        s
    }

    #[test]
    fn canvas_matches_the_sdk_frame_for_frame() {
        let _guard = crate::ui::SCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let damage = [DamageRect::new(0.0, 0.0, 80.0, 90.0), DamageRect::new(100.0, 60.0, 70.0, 60.0)];
        let frames: [(u32, Option<&[DamageRect]>); 5] =
            [(0, None), (1, Some(&damage[..])), (2, Some(&[][..])), (3, None), (4, Some(&damage[..]))];
        for scale in [1.0f32, 1.5, 2.0] {
            let mut sdk = SceneCanvas::new(180.0, 140.0);
            let mut fast = Canvas::new(180.0, 140.0);
            for (k, dmg) in frames {
                let want = sdk.frame_damaged(scale, 7, |dl| dl.append(layer()), |dl| dl.append(live(k)), dmg).pixels.to_vec();
                let got = fast.frame_damaged(scale, 7, |dl| dl.append(layer()), |dl| dl.append(live(k)), dmg).pixels.to_vec();
                assert!(got == want, "scale {scale}, frame {k}");
            }
            sdk.resize(200.0, 120.0);
            fast.resize(200.0, 120.0);
            let want = sdk.frame_damaged(scale, 9, |dl| dl.append(layer()), |dl| dl.append(live(5)), None).pixels.to_vec();
            let got = fast.frame_damaged(scale, 9, |dl| dl.append(layer()), |dl| dl.append(live(5)), None).pixels.to_vec();
            assert!(got == want, "resized scale {scale}");
        }
    }

    #[test]
    fn solid_fill_rect_matches_the_general_path() {
        fn old_fill_rect(fb: &mut Framebuffer, clips: &[Clip], rect: Rect, top: Color, bottom: Color, vertical: bool, s: f32) -> bool {
            let (x, y, w, h) = (rect.x * s, rect.y * s, rect.w * s, rect.h * s);
            if !(safe(x) && safe(y) && safe(w) && safe(h) && safe(x + w) && safe(y + h) && clips_safe(clips)) {
                return false;
            }
            let fill = Fill::grad(top, bottom, vertical, x, y, w, h);
            let (cx, cy, hx, hy) = (x + w * 0.5, y + h * 0.5, w * 0.5, h * 0.5);
            draw_convex(fb, clips, [x, y, x + w, y + h], |px, py| sd_round(px, py, cx, cy, hx, hy, 0.0), Some(Clip { cx, cy, hx, hy, r: 0.0 }), &fill);
            true
        }
        let (w, h) = (96usize, 72usize);
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };
        let unit = |v: u32| (v >> 8) as f32 / (1u32 << 24) as f32;
        let scales = [1.0f32, 1.25, 1.5, 2.0, 3.0];
        for k in 0..4000 {
            let s = scales[k % scales.len()];
            let (rx, ry, rw, rh) = match k % 16 {
                0 => (0.0, 0.0, 0.0, 0.0),
                1 => (10.0, 10.0, 0.0, 20.0),
                2 => (10.0, 10.0, 20.0, 0.0),
                3 => (20.0, 20.0, -3.0, 10.0),
                4 => (20.0, 20.0, 10.0, -3.0),
                5 => (f32::NAN, 1.0, 2.0, 3.0),
                6 => (1.0, f32::INFINITY, 2.0, 3.0),
                7 => (-100.0, -100.0, 20.0, 20.0),
                8 => (90.0, 60.0, 30.0, 30.0),
                9 => (0.0, 0.0, w as f32 / s, h as f32 / s),
                10 => (1.0 / s, 2.0 / s, 1.0 / s, 1.0 / s),
                _ => {
                    let mut x = (unit(next()) * 1.3 - 0.1) * (w as f32 / s);
                    let mut y = (unit(next()) * 1.3 - 0.1) * (h as f32 / s);
                    let mut rw = (unit(next()) * 0.8 - 0.05) * (w as f32 / s);
                    let mut rh = (unit(next()) * 0.8 - 0.05) * (h as f32 / s);
                    // Mix exact integer extents in with the fractional ones, as the columns are at 1x/2x.
                    if k % 4 == 0 {
                        x = x.round();
                        rw = rw.round();
                    }
                    if k % 4 == 1 {
                        y = y.round();
                        rh = rh.round();
                    }
                    if k % 8 == 2 {
                        x = x.round();
                        rw = rw.round();
                        y = y.round();
                        rh = rh.round();
                    }
                    let _ = (&mut x, &mut y, &mut rw, &mut rh);
                    (x, y, rw, rh)
                }
            };
            let rect = Rect::new(rx, ry, rw, rh);
            let alpha: u32 = match k % 8 {
                0 => 0,
                1 => 255,
                _ => next() % 256,
            };
            let color = Color((alpha << 24) | (next() & 0x00ff_ffff));
            let bottom = if k % 23 == 0 { Color((alpha << 24) | ((color.0 ^ 0x0000_ff00) & 0x00ff_ffff)) } else { color };
            let clips: Vec<Clip> = match k % 5 {
                0 => Vec::new(),
                1 => vec![make_clip(Rect::new(0.0, 0.0, w as f32 / s, h as f32 / s), 0.0, s)],
                2 => vec![make_clip(Rect::new(4.0, 4.0, 50.0, 40.0), 8.0, s)],
                3 => vec![make_clip(Rect::new(-5.0, 10.0, 40.0, 60.0), 3.0, s), make_clip(Rect::new(20.0, -4.0, 60.0, 50.0), 0.0, s)],
                _ => vec![make_clip(Rect::new(10.0, 10.0, 60.0, 40.0), (next() % 16) as f32, s)],
            };
            let mut old_fb = Framebuffer::new(w, h);
            let mut new_fb = Framebuffer::new(w, h);
            let mut px = 0x1020_3040u32;
            for p in old_fb.pixels.iter_mut() {
                px = px.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *p = px & 0x00ff_ffff;
            }
            new_fb.pixels.copy_from_slice(&old_fb.pixels);
            let old_ok = old_fill_rect(&mut old_fb, &clips, rect, color, bottom, false, s);
            let new_ok = fill_rect(&mut new_fb, &clips, rect, color, bottom, false, s);
            assert_eq!(old_ok, new_ok, "case {k} scale {s} return");
            assert!(old_fb.pixels == new_fb.pixels, "case {k} scale {s} rect {rect:?} differs");
        }
    }
}
