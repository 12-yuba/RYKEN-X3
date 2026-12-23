//! 曲线自绘：把采样点画进 `SharedPixelBuffer`
//!
//! 为什么手绘：Slint 用**软件渲染器**（不碰 GPU），没有 Canvas 2D 可用。
//! 手绘反而更可控：每帧只需一次整块 blit，内存就是一块 W×H×3 的像素缓冲。
//!
//! 绘制顺序：底色 → 时间网格 → 四个独立轴 → 功率面积 → 叠加曲线和定位线。
//!
//! 抽稀策略沿用原 Electron 版：**按像素列取该列的最小/最大值**画竖条，
//! 保证 25 万点也不丢尖峰；点数少于宽度时直接连线。

use slint::{Rgb8Pixel, SharedPixelBuffer};
use rkx3_app::Point;
use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use std::sync::OnceLock;

/// 一条曲线
pub struct Series<'a> {
    pub color: Rgb8Pixel,
    pub points: &'a [Point],
    pub value: fn(&Point) -> f32,
}

impl Series<'_> {
    fn samples(&self) -> impl Iterator<Item = (f32, f32)> + '_ {
        self.points.iter().map(|p| (p.t as f32, (self.value)(p)))
    }
}

/// Series order starts with V/A/W/Wh and adds Ah and signed temperature. `scale` is the window DPI
/// factor; image dimensions are still supplied in physical pixels.
#[derive(Clone, Debug)]
pub struct PlotOptions {
    /// Series order: voltage, current, power, energy, capacity, temperature.
    pub visible: [bool; 6],
    pub multipliers: [f32; 6],
    pub fill_power: bool,
    pub scale: f32,
    pub selected_average: Option<f32>,
    /// Colored card-selected marker label, drawn beside its vertical guide.
    pub marker_label: String,
    pub marker_color: Option<Rgb8Pixel>,
}

impl Default for PlotOptions {
    fn default() -> Self {
        Self {
            visible: [true, true, true, false, false, false],
            multipliers: [1.05, 1.10, 1.40, 1.15, 1.15, 1.10],
            fill_power: true,
            scale: 1.0,
            selected_average: None,
            marker_label: String::new(),
            marker_color: None,
        }
    }
}

pub const WHITE: Rgb8Pixel = Rgb8Pixel { r: 255, g: 255, b: 255 };
pub const GRID: Rgb8Pixel = Rgb8Pixel { r: 238, g: 241, b: 245 };
pub const GRID_STRONG: Rgb8Pixel = Rgb8Pixel { r: 214, g: 220, b: 230 };
pub const AXIS: Rgb8Pixel = Rgb8Pixel { r: 200, g: 208, b: 218 };

struct Canvas<'a> {
    buf: &'a mut [Rgb8Pixel],
    w: usize,
    h: usize,
    clip: Option<(isize, isize, isize, isize)>,
    font: Option<&'static FontArc>,
}

impl Canvas<'_> {
    #[inline]
    fn put(&mut self, x: isize, y: isize, c: Rgb8Pixel) {
        if let Some((x0, y0, x1, y1)) = self.clip {
            if x < x0 || x > x1 || y < y0 || y > y1 { return; }
        }
        if x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x < self.w && y < self.h {
            self.buf[y * self.w + x] = c;
        }
    }

    /// Bresenham 直线
    fn line(&mut self, x0: isize, y0: isize, x1: isize, y1: isize, c: Rgb8Pixel) {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let (mut x, mut y, mut err) = (x0, y0, dx + dy);
        loop {
            self.put(x, y, c);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn fill(&mut self, c: Rgb8Pixel) {
        for p in self.buf.iter_mut() {
            *p = c;
        }
    }

    fn fill_rounded_rect(&mut self, x: isize, y: isize, width: usize, height: usize, radius: isize, c: Rgb8Pixel) {
        let (width, height) = (width as isize, height as isize);
        if width <= 0 || height <= 0 { return; }
        let radius = radius.max(0).min(width / 2).min(height / 2);
        let r2 = radius * radius;
        for dy in 0..height {
            for dx in 0..width {
                let cx = if dx < radius { radius - 1 } else if dx >= width - radius { width - radius } else { continue; };
                let cy = if dy < radius { radius - 1 } else if dy >= height - radius { height - radius } else { continue; };
                let ddx = dx - cx;
                let ddy = dy - cy;
                if ddx * ddx + ddy * ddy <= r2 { self.put(x + dx, y + dy, c); }
            }
            if dy >= radius && dy < height - radius {
                self.hline(y + dy, x, x + width - 1, c);
            } else if radius > 0 {
                let inset = (radius * radius - (radius - 1 - if dy < radius { dy } else { height - 1 - dy }).pow(2)).max(0);
                let inset = radius - (inset as f64).sqrt().floor() as isize;
                self.hline(y + dy, x + inset, x + width - inset - 1, c);
            } else {
                self.hline(y + dy, x, x + width - 1, c);
            }
        }
    }

    fn hline(&mut self, y: isize, x0: isize, x1: isize, c: Rgb8Pixel) {
        for x in x0..=x1 {
            self.put(x, y, c);
        }
    }

    fn vline(&mut self, x: isize, y0: isize, y1: isize, c: Rgb8Pixel) {
        for y in y0..=y1 {
            self.put(x, y, c);
        }
    }

    fn blend(&mut self, x: isize, y: isize, c: Rgb8Pixel, alpha: f32) {
        if let Some((x0, y0, x1, y1)) = self.clip {
            if x < x0 || x > x1 || y < y0 || y > y1 { return; }
        }
        if x < 0 || y < 0 { return; }
        let (x, y) = (x as usize, y as usize);
        if x >= self.w || y >= self.h { return; }
        let a = alpha.clamp(0.0, 1.0);
        let dst = self.buf[y * self.w + x];
        self.buf[y * self.w + x] = Rgb8Pixel {
            r: (c.r as f32 * a + dst.r as f32 * (1.0 - a)).round() as u8,
            g: (c.g as f32 * a + dst.g as f32 * (1.0 - a)).round() as u8,
            b: (c.b as f32 * a + dst.b as f32 * (1.0 - a)).round() as u8,
        };
    }

    fn blend_vline(&mut self, x: isize, y0: isize, y1: isize, c: Rgb8Pixel, alpha: f32) {
        for y in y0..=y1 { self.blend(x, y, c, alpha); }
    }

    fn text(&mut self, mut x: isize, y: isize, text: &str, c: Rgb8Pixel, scale: f32, align: i8) {
        if let Some(font) = self.font {
            let size = scale * 7.0;
            let scaled = font.as_scaled(PxScale::from(size));
            let width: f32 = text.chars().map(|ch| scaled.h_advance(scaled.glyph_id(ch))).sum();
            if align == 1 { x -= width.round() as isize; }
            if align == 2 { x -= (width * 0.5).round() as isize; }
            let baseline = y as f32 + scaled.ascent();
            let mut caret = x as f32;
            for ch in text.chars() {
                let id = scaled.glyph_id(ch);
                let glyph = id.with_scale_and_position(PxScale::from(size), ab_glyph::point(caret, baseline));
                if let Some(outline) = font.outline_glyph(glyph) {
                    let bounds = outline.px_bounds();
                    outline.draw(|gx, gy, coverage| {
                        let px = bounds.min.x.floor() as isize + gx as isize;
                        let py = bounds.min.y.floor() as isize + gy as isize;
                        self.blend(px, py, c, coverage);
                    });
                }
                caret += scaled.h_advance(id);
            }
            return;
        }
        // Fallback for systems where no outline font can be loaded.
        let width = text_width(text, scale);
        if align == 1 { x -= width; }
        if align == 2 { x -= width / 2; }
        for ch in text.chars() {
            let glyph = glyph(ch);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        let left = (col as f32 * scale).round() as isize;
                        let right = ((col + 1) as f32 * scale).round() as isize;
                        let top = (row as f32 * scale).round() as isize;
                        let bottom = ((row + 1) as f32 * scale).round() as isize;
                        for sy in top..bottom {
                            for sx in left..right {
                                self.put(x + sx, y + sy, c);
                            }
                        }
                    }
                }
            }
            x += (6.0 * scale).round() as isize;
        }
    }

    fn ring(&mut self, x: isize, y: isize, radius: isize, thickness: isize, c: Rgb8Pixel) {
        let inner = (radius - thickness).max(0).pow(2);
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                let distance = dx * dx + dy * dy;
                if distance <= radius * radius {
                    self.put(x + dx, y + dy, if distance < inner { WHITE } else { c });
                }
            }
        }
    }
}

/// 全局范围节选条：全记录的功率轮廓 + 当前可视窗口框。
/// 对应 Windows x86 的 `ovCv`；窗口之外压暗，框两侧画蓝色抓手。
pub fn render_overview(w: usize, h: usize, points: &[Point], view: (f64, f64)) -> SharedPixelBuffer<Rgb8Pixel> {
    let w = w.max(32); let h = h.max(16);
    let bg = Rgb8Pixel { r: 248, g: 250, b: 252 };
    let mut buf = vec![bg; w * h];
    let mut cv = Canvas { buf: &mut buf, w, h, clip: None, font: chart_font() };
    for x in 0..w {
        cv.put(x as isize, 0, Rgb8Pixel { r: 230, g: 235, b: 242 });
        cv.put(x as isize, (h - 1) as isize, Rgb8Pixel { r: 230, g: 235, b: 242 });
    }
    for y in 0..h {
        cv.put(0, y as isize, Rgb8Pixel { r: 230, g: 235, b: 242 });
        cv.put((w - 1) as isize, y as isize, Rgb8Pixel { r: 230, g: 235, b: 242 });
    }
    if points.is_empty() {
        let mut pb = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
        pb.make_mut_slice().copy_from_slice(&buf);
        return pb;
    }
    let first = points.iter().map(|p| p.t).fold(f64::INFINITY, f64::min);
    let last = points.iter().map(|p| p.t).fold(f64::NEG_INFINITY, f64::max);
    let span = (last - first).max(1e-6);
    let peak = points.iter().filter(|p| p.p.is_finite() && p.p > 0.0)
        .map(|p| p.p).fold(0.0f32, f32::max).max(1e-6);
    let pad = 4usize;
    let plot_h = h.saturating_sub(pad * 2).max(1) as f32;
    let x_of = |t: f64| -> isize { (((t - first) / span * (w - 2) as f64) + 1.0).round() as isize };
    let y_of = |p: f32| -> isize { (h as f32 - pad as f32 - (p / peak).clamp(0.0, 1.0) * plot_h).round() as isize };
    let base = (h - pad) as isize;
    let area = Rgb8Pixel { r: 100, g: 116, b: 139 };
    let edge = Rgb8Pixel { r: 71, g: 85, b: 105 };
    if points.len() >= w {
        let mut cols = vec![f32::NEG_INFINITY; w];
        for p in points {
            if !p.p.is_finite() { continue; }
            let x = x_of(p.t).clamp(0, w as isize - 1) as usize;
            if p.p > cols[x] { cols[x] = p.p; }
        }
        let mut last_y: Option<isize> = None;
        for (x, &p) in cols.iter().enumerate() {
            if p.is_finite() { last_y = Some(y_of(p)); }
            if let Some(y) = last_y {
                cv.blend_vline(x as isize, y, base, area, 0.55);
                cv.blend(x as isize, y, edge, 0.85);
            }
        }
    } else {
        let mut previous: Option<&Point> = None;
        for x in 0..w {
            let t = first + (x as f64 / (w - 1).max(1) as f64) * span;
            let idx = points.partition_point(|p| p.t < t).min(points.len() - 1);
            let p = if idx > 0 && (points[idx - 1].t - t).abs() < (points[idx].t - t).abs() { &points[idx - 1] } else { &points[idx] };
            let y = y_of(if p.p.is_finite() { p.p } else { 0.0 });
            cv.blend_vline(x as isize, y, base, area, 0.55);
            cv.blend(x as isize, y, edge, 0.85);
            if let Some(prev) = previous {
                let px = x_of(prev.t);
                cv.line(px, y_of(prev.p), x as isize, y, edge);
            }
            previous = Some(p);
        }
    }
    let va = view.0.clamp(first, last);
    let vb = view.1.clamp(first, last);
    let mut xa = x_of(va);
    let mut xb = x_of(vb);
    if xb - xa < 3 { let c = (xa + xb) / 2; xa = c - 1; xb = c + 2; }
    xa = xa.clamp(1, w as isize - 2); xb = xb.clamp(1, w as isize - 2);
    for x in 1..xa { cv.blend_vline(x, 1, (h - 2) as isize, Rgb8Pixel { r: 15, g: 23, b: 42 }, 0.10); }
    for x in xb..(w as isize - 1) { cv.blend_vline(x, 1, (h - 2) as isize, Rgb8Pixel { r: 15, g: 23, b: 42 }, 0.10); }
    let blue = Rgb8Pixel { r: 37, g: 99, b: 235 };
    // 选中范围的“边框”效果：上/下 3px、左右 5px 蓝色框，边缘再加一条亮边，
    // 拖动左右边缘/整段时一眼能看出当前粗选范围是否处于选中状态。
    let inner_glow = Rgb8Pixel { r: 147, g: 197, b: 253 };
    for x in xa..=xb {
        for d in 0..3isize {
            cv.put(x, 1 + d, blue);
            cv.put(x, (h - 2) as isize - d, blue);
        }
        cv.put(x, 4, inner_glow);
        cv.put(x, (h - 5) as isize, inner_glow);
    }
    for x in xa.max(1)..=(xa + 4).min(w as isize - 2) {
        cv.vline(x, 1, (h - 2) as isize, blue);
    }
    for x in (xb - 4).max(1)..=xb.min(w as isize - 2) {
        cv.vline(x, 1, (h - 2) as isize, blue);
    }
    let mut pb = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
    pb.make_mut_slice().copy_from_slice(&buf);
    pb
}

fn data_plus(p: &Point) -> f32 { p.dp }
fn data_minus(p: &Point) -> f32 { p.dm }
fn cc_one(p: &Point) -> f32 { p.cc1 }
fn cc_two(p: &Point) -> f32 { p.cc2 }

/// Mini chart's drawable horizontal pixel bounds; shared with pointer-to-time mapping.
pub fn data_line_x_bounds(w: usize, scale: f32) -> (usize, usize) {
    let w = w.max(64);
    let scale = dpi(scale);
    let margin = ((34.0 * scale).round() as usize).clamp(8, w / 4);
    let x0 = margin.min(w.saturating_sub(8));
    let x1 = w.saturating_sub(1 + margin);
    (x0, x1)
}

/// 首页白底数据线卡右侧的小曲线：只画已记录点（随开始/停止记录开启/冻结），
/// 与主图共用时间范围；hover_t 与主图相同，画纵向游标及同时间四路采样点。
pub fn render_data_line_mini(points: &[Point], tmin: f32, tmax: f32,
    hover_t: Option<f32>, w: usize, h: usize, scale: f32) -> SharedPixelBuffer<Rgb8Pixel> {
    let w = w.max(64); let h = h.max(32);
    let mut buf = vec![WHITE; w * h];
    let mut cv = Canvas { buf: &mut buf, w, h, clip: None, font: chart_font() };
    cv.fill(WHITE);
    let (x0, x1) = data_line_x_bounds(w, scale);
    let scale = dpi(scale);
    let y0 = ((6.0 * scale).round() as usize).min(h.saturating_sub(10));
    let y1 = h.saturating_sub(1 + (5.0 * scale).round() as usize);
    if x1 <= x0 + 4 || y1 <= y0 + 4 { return SharedPixelBuffer::new(w as u32, h as u32); }
    let tmin = if tmin.is_finite() { tmin.max(0.0) } else { 0.0 };
    let tmax = if tmax.is_finite() && tmax > tmin { tmax } else { tmin + 1.0 };
    let span = (tmax as f64 - tmin as f64).max(f64::EPSILON);
    let x_of = |t: f32| -> isize {
        (x0 as f64 + (t as f64 - tmin as f64) / span * (x1 - x0) as f64).round() as isize
    };
    let (data_top, cc_top) = data_line_axis_tops(points, tmin, tmax);
    let gh = (y1 - y0) as f32;
    let data_y = |v: f32| -> isize { y1 as isize - ((v.max(0.0) / data_top).clamp(0.0, 1.0) * gh).round() as isize };
    let cc_y = |v: f32| -> isize { y1 as isize - ((v.max(0.0) / cc_top).clamp(0.0, 1.0) * gh).round() as isize };
    let grid = Rgb8Pixel { r: 231, g: 236, b: 244 };
    for fraction in [0.0f32, 0.5, 1.0] {
        cv.hline(y1 as isize - (fraction * gh).round() as isize, x0 as isize, x1 as isize, grid);
    }
    let left_axis = Rgb8Pixel { r: 147, g: 197, b: 253 };
    let right_axis = Rgb8Pixel { r: 196, g: 181, b: 253 };
    cv.vline(x0 as isize, y0 as isize, y1 as isize, left_axis);
    cv.vline(x1 as isize, y0 as isize, y1 as isize, right_axis);
    let label_scale = (1.35 * scale).max(1.0);
    cv.text(0, y0 as isize, "D+/D−", left_axis, label_scale, 0);
    let right_label = "CC1/2";
    cv.text((w as isize - text_width(right_label, label_scale)).max(x1 as isize + 2), y0 as isize,
        right_label, right_axis, label_scale, 0);
    let series: [(Rgb8Pixel, fn(&Point) -> f32, bool); 4] = [
        (Rgb8Pixel { r: 37, g: 99, b: 235 }, data_plus, false),
        (Rgb8Pixel { r: 217, g: 119, b: 6 }, data_minus, false),
        (Rgb8Pixel { r: 15, g: 157, b: 143 }, cc_one, true),
        (Rgb8Pixel { r: 124, g: 58, b: 237 }, cc_two, true),
    ];
    for (color, value, right_scale) in series.iter().copied() {
        let series = Series { color, points, value };
        let mut previous: Option<(isize, isize)> = None;
        visible_samples(&series, tmin, tmax, |sample| {
            let Some((t, v)) = sample else { previous = None; return; };
            let y = if right_scale { cc_y(v) } else { data_y(v) };
            let here = (x_of(t), y);
            if let Some((px, py)) = previous { cv.line(px, py, here.0, here.1, color); }
            previous = Some(here);
        });
    }
    if let Some(t) = hover_t.filter(|t| t.is_finite() && *t >= tmin && *t <= tmax) {
        let x = x_of(t).clamp(x0 as isize, x1 as isize);
        let step = (5.0 * scale).round().max(3.0) as isize;
        let dash = (2.0 * scale).round().max(2.0) as isize;
        let cursor = Rgb8Pixel { r: 107, g: 114, b: 128 };
        let mut y = y0 as isize;
        while y <= y1 as isize {
            cv.vline(x, y, (y + dash - 1).min(y1 as isize), cursor);
            y += step;
        }
        if !points.is_empty() {
            let at = points.partition_point(|p| p.t < t as f64).min(points.len() - 1);
            let idx = if at > 0 && (points[at - 1].t - t as f64).abs() < (points[at].t - t as f64).abs() { at - 1 } else { at };
            let point = &points[idx];
            let radius = (2.5 * scale).round().max(2.0) as isize;
            let thickness = (1.0 * scale).round().max(1.0) as isize;
            for (color, value, right_scale) in series.iter().copied() {
                let y = if right_scale { cc_y(value(point)) } else { data_y(value(point)) };
                cv.ring(x, y, radius, thickness, color);
            }
        }
    }
    let mut pb = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
    pb.make_mut_slice().copy_from_slice(&buf);
    pb
}

pub fn data_line_axis_tops(points: &[Point], tmin: f32, tmax: f32) -> (f32, f32) {
    let pair_peak = |a: fn(&Point) -> f32, b: fn(&Point) -> f32| {
        points.iter().filter(|point| point.t >= tmin as f64 && point.t <= tmax as f64)
            .flat_map(|point| [a(point), b(point)]).filter(|value| value.is_finite() && *value >= 0.0)
            .fold(0.0f32, f32::max)
    };
    let data_peak = pair_peak(data_plus, data_minus);
    let cc_peak = pair_peak(cc_one, cc_two);
    (if data_peak > 0.0 { nice_axis(data_peak).0 } else { 5.0 },
     if cc_peak > 0.0 { nice_axis(cc_peak).0 } else { 5.0 })
}

fn text_width(text: &str, scale: f32) -> isize {
    if let Some(font) = chart_font() {
        let scaled = font.as_scaled(PxScale::from(scale * 7.0));
        return text.chars().map(|ch| scaled.h_advance(scaled.glyph_id(ch))).sum::<f32>().ceil() as isize;
    }
    text.chars().count() as isize * (6.0 * scale).round() as isize - scale.round() as isize
}

/// Anti-aliased UI font for chart labels (x86 uses Segoe UI / system sans).
fn chart_font() -> Option<&'static FontArc> {
    static FONT: OnceLock<Option<FontArc>> = OnceLock::new();
    FONT.get_or_init(|| {
        // 用户指定字体：随程序内嵌，不依赖目标机器是否安装 Roboto。
        const ROBOTO: &[u8] = include_bytes!("../resources/Roboto-Regular.ttf");
        if let Ok(font) = FontArc::try_from_slice(ROBOTO) {
            return Some(font);
        }
        #[cfg(windows)]
        let candidates = {
            let root = std::env::var_os("WINDIR").map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
            vec![root.join("Fonts/segoeui.ttf"), root.join("Fonts/arial.ttf")]
        };
        #[cfg(not(windows))]
        let candidates = vec![
            std::path::PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"),
            std::path::PathBuf::from("/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf"),
        ];
        candidates.into_iter().find_map(|path| std::fs::read(path).ok().and_then(|bytes| FontArc::try_from_vec(bytes).ok()))
    }).as_ref()
}

fn glyph(ch: char) -> [u8; 7] {
    match ch {
        '0' => [14,17,19,21,25,17,14], '1' => [4,12,4,4,4,4,14],
        '2' => [14,17,1,2,4,8,31], '3' => [30,1,1,14,1,1,30],
        '4' => [2,6,10,18,31,2,2], '5' => [31,16,16,30,1,1,30],
        '6' => [14,16,16,30,17,17,14], '7' => [31,1,2,4,8,8,8],
        '8' => [14,17,17,14,17,17,14], '9' => [14,17,17,15,1,1,14],
        'P' => [30,17,17,30,16,16,16], 'V' => [17,17,17,17,17,10,4], 'A' => [14,17,17,31,17,17,17],
        'W' => [17,17,17,21,21,21,10], 'h' => [16,16,22,25,17,17,17],
        'k' => [16,16,18,20,24,20,18], 'C' => [14,17,16,16,16,17,14],
        '°' => [6,9,9,6,0,0,0],
        ':' => [0,4,4,0,4,4,0], '.' => [0,0,0,0,0,6,6],
        '-' => [0,0,0,31,0,0,0], ' ' => [0;7], _ => [0;7],
    }
}

/// 测试用默认渲染入口（x86 默认只显示 V/A/P）。
#[cfg(test)]
pub fn render(
    w: usize,
    h: usize,
    series: &[Series<'_>],
    tmin: f32,
    tmax: f32,
    empty_hint: bool,
    hover_t: Option<f32>,
    marker_t: Option<f32>,
) -> SharedPixelBuffer<Rgb8Pixel> {
    render_with_options(w, h, series, tmin, tmax, empty_hint, hover_t, marker_t, None, None, &PlotOptions::default())
}

fn dpi(scale: f32) -> f32 {
    if scale.is_finite() { scale.clamp(0.5, 4.0) } else { 1.0 }
}

/// x86 红线：左侧轴按“先勾的贴近绘图区”依次外排 52px，右侧同理。
/// 这里的系列顺序与绘图一致: V, I, P, Wh(e), Ah, 温度。
pub fn axis_is_left(index: usize) -> bool {
    matches!(index, 0 | 1 | 5)
}

/// Shared by rendering and pointer/drag time conversion; prevents DPI-dependent
/// cursor offsets. Margins grow only for visible left/right axes, matching the
/// Windows desktop chart (52px per axis plus 16px edge padding).
pub fn plot_x_bounds_for(w: usize, scale: f32, visible: &[bool; 6]) -> (usize, usize) {
    let w = w.max(32);
    let unit = dpi(scale).min(w as f32 * 0.65 / 326.0);
    let left_axes = (0..6).filter(|&i| visible[i] && axis_is_left(i)).count();
    let right_axes = (0..6).filter(|&i| visible[i] && !axis_is_left(i)).count();
    let left = ((16.0 + left_axes as f32 * 52.0) * unit).round() as usize;
    let right_margin = ((16.0 + right_axes as f32 * 52.0) * unit).round() as usize;
    let right = w.saturating_sub(1 + right_margin);
    if right <= left + 1 {
        let fallback_left = (w / 5).max(8);
        (fallback_left.min(w - 2), w.saturating_sub(8).max(fallback_left + 1))
    } else {
        (left, right)
    }
}

/// Compatibility helper for the default view (V/A/W visible).
#[cfg(test)]
pub fn plot_x_bounds(w: usize, scale: f32) -> (usize, usize) {
    plot_x_bounds_for(w, scale, &PlotOptions::default().visible)
}

pub fn render_with_options(
    w: usize,
    h: usize,
    series: &[Series<'_>],
    tmin: f32,
    tmax: f32,
    empty_hint: bool,
    hover_t: Option<f32>,
    marker_t: Option<f32>,
    measure_a_t: Option<f32>,
    measure_b_t: Option<f32>,
    options: &PlotOptions,
) -> SharedPixelBuffer<Rgb8Pixel> {
    render_with_options_and_axes(w, h, series, tmin, tmax, empty_hint, hover_t, marker_t,
        measure_a_t, measure_b_t, options).0
}

/// 与 `render_with_options` 相同，同时返回各系列当前轴的取整上限（供 x86 底部脚注）。
pub fn render_with_options_and_axes(
    w: usize,
    h: usize,
    series: &[Series<'_>],
    tmin: f32,
    tmax: f32,
    empty_hint: bool,
    hover_t: Option<f32>,
    marker_t: Option<f32>,
    measure_a_t: Option<f32>,
    measure_b_t: Option<f32>,
    options: &PlotOptions,
) -> (SharedPixelBuffer<Rgb8Pixel>, [Option<f32>; 6]) {
    let (w, h) = (w.max(32), h.max(32));
    let mut buf = vec![WHITE; w * h];
    let mut cv = Canvas { buf: &mut buf, w, h, clip: None, font: chart_font() };
    cv.fill(WHITE);
    let scale = dpi(options.scale);
    let (x0, x1) = plot_x_bounds_for(w, scale, &options.visible);
    let margin_scale = scale.min(h as f32 * 0.55 / 70.0);
    let y0 = (30.0 * margin_scale).round() as usize;
    let y1 = h - 1 - (40.0 * margin_scale).round() as usize;
    let (gw, gh) = (x1 - x0, y1 - y0);
    let tmin = if tmin.is_finite() { tmin.max(0.0) } else { 0.0 };
    let tmax = if tmax.is_finite() && tmax > tmin { tmax } else { tmin + 1.0 };
    let span = (tmax as f64 - tmin as f64).max(f64::EPSILON);
    let x_of = |t: f32| -> isize {
        (x0 as f64 + (t as f64 - tmin as f64) / span * gw as f64).round() as isize
    };
    let mut axes = [(1.2, 0.3); 6];
    let mut columns = Vec::new();
    for (index, s) in series.iter().take(6).enumerate() {
        let mut peak = 0.0f32;
        let mut cols = vec![Column::default(); gw + 1];
        let mut run = 0usize;
        if !empty_hint && options.visible[index] {
            visible_samples(s, tmin, tmax, |sample| {
                let Some((t, value)) = sample else { run += 1; return; };
                peak = peak.max(value);
                let x = (x_of(t) - x0 as isize).clamp(0, gw as isize) as usize;
                cols[x].add(value, run);
            });
        }
        let multiplier = if options.multipliers[index].is_finite() {
            options.multipliers[index].clamp(1.0, 4.0)
        } else { PlotOptions::default().multipliers[index] };
        // The HTML reference substitutes 1 for an empty/zero-only series.
        axes[index] = nice_axis(if peak > 0.0 { peak * multiplier } else { multiplier });
        columns.push(cols);
    }
    if empty_hint {
        // Windows x86 空态仍显示完整坐标系：固定 0–60s，并以各轴默认量程
        // （V30 / I5 / P150 / Wh100 / Ah5 / ℃60）取整显示。
        for (index, default_top) in [30.0f32, 5.0, 150.0, 100.0, 5.0, 60.0].into_iter().enumerate() {
            if options.visible[index] { axes[index] = nice_axis(default_top); }
        }
    }
    // Windows x86：所有轴（包括温度）均为 0 基线向上增长，不做 ± 对称量程。
    let y_of = |value: f32, index: usize| -> isize {
        (y1 as f32 - (value / axes[index].0).clamp(0.0, 1.0) * gh as f32).round() as isize
    };

    for i in 0..=6 {
        cv.hline((y0 + gh * i / 6) as isize, x0 as isize, x1 as isize, GRID);
    }
    cv.clip = None;
    // 用户两次反馈坐标轴标签过小；改用指定的 Roboto，并比 x86 10.5px
    // 放大约 73%（逻辑 18px），窗口变窄时仍按比例收缩。
    let font_scale = (2.6 * scale).min(2.6 * w as f32 / 600.0).max(1.15);
    let (ticks, time_step) = time_ticks(tmin, tmax, gw, font_scale);
    for tick in ticks {
        let x = x_of(tick);
        cv.vline(x, y0 as isize, y1 as isize, GRID);
        let label = format_time(tick, time_step);
        cv.text(x, y1 as isize + (9.0 * margin_scale).round() as isize, &label,
            Rgb8Pixel { r: 138, g: 147, b: 163 }, font_scale, 2);
    }
    // Windows x86: 功率面积在网格之后以半透明红覆盖，不是预先混成不透明色。
    cv.clip = Some((x0 as isize, y0 as isize, x1 as isize, y1 as isize));
    if !empty_hint && options.fill_power && options.visible[2] && columns.len() > 2 {
        paint_columns(&mut cv, &columns[2], x0, y1, |v| y_of(v, 2),
            Rgb8Pixel { r: 220, g: 38, b: 38 }, true, scale, 0.10);
    }
    cv.clip = None;

    // Windows x86 轴位：先勾选的曲线轴靠近绘图区，后勾选的向外排；
    // 左轴 V/I/温度，右轴 P/Ah/Wh。轴间距 52px，与 x86 的 AXIS_GAP 一致。
    let axis_unit = scale.min(w as f32 * 0.65 / 326.0);
    let mut left_slot = 0usize;
    let mut right_slot = 0usize;
    let mut axis_slots = [None; 6];
    // x86 SERIES order for axis slots: V, I, P, Ah(index 4 here), Wh(index 3), temp.
    for index in [0usize, 1, 2, 4, 3, 5] {
        let Some(s) = series.get(index) else { continue; };
        if !options.visible[index] { continue; }
        let left_axis = axis_is_left(index);
        let slot = if left_axis { let n = left_slot; left_slot += 1; n }
                   else { let n = right_slot; right_slot += 1; n };
        axis_slots[index] = Some((left_axis, slot, s.color));
    }
    for (index, s) in series.iter().take(6).enumerate() {
        if !options.visible[index] { continue; }
        let Some((left_axis, slot, _)) = axis_slots[index] else { continue; };
        let x = if left_axis {
            (x0 as f32 - (16.0 + slot as f32 * 52.0) * axis_unit).round() as isize
        } else {
            (x1 as f32 + (16.0 + slot as f32 * 52.0) * axis_unit).round() as isize
        };
        let color = s.color;
        let pale = Rgb8Pixel { r: ((color.r as u16 + 510) / 3) as u8,
            g: ((color.g as u16 + 510) / 3) as u8, b: ((color.b as u16 + 510) / 3) as u8 };
        cv.vline(x, y0 as isize, y1 as isize, pale);
        cv.text(x, (y0 as isize - (30.0 * margin_scale).round() as isize).max(0),
            ["V", "A", "W", "Wh", "Ah", "°C"][index], color, font_scale, 2);
        let (top, step) = axes[index];
        let count = ((top / step).round() as usize).min(12);
        let gap = (8.0 * axis_unit).round().max(3.0) as isize;
        let stride = ((7.0 * font_scale + 4.0 * scale) / (gh as f32 / count.max(1) as f32)).ceil().max(1.0) as usize;
        let ticks: Vec<isize> = (0..=count as isize).collect();
        for (tick_index, tick) in ticks.into_iter().enumerate() {
            if tick_index % stride != 0 { continue; }
            let value = tick as f32 * step;
            let y = y_of(value, index);
            let dir = if left_axis { -1 } else { 1 };
            cv.hline(y, x.min(x + dir * gap / 2), x.max(x + dir * gap / 2), pale);
            let label = format_axis_x86(value);
            cv.text(x + dir * gap, y - (3.5 * font_scale).round() as isize,
                &label, color, font_scale, if left_axis { 1 } else { 0 });
        }
    }

    // Keep the frame beneath the curves so a 0 V flat line stays visible on the baseline.
    cv.hline(y0 as isize, x0 as isize, x1 as isize, AXIS);
    cv.hline(y1 as isize, x0 as isize, x1 as isize, GRID_STRONG);
    cv.vline(x0 as isize, y0 as isize, y1 as isize, AXIS);
    cv.vline(x1 as isize, y0 as isize, y1 as isize, AXIS);
    cv.clip = Some((x0 as isize, y0 as isize, x1 as isize, y1 as isize));
    if !empty_hint {
        for (index, s) in series.iter().take(6).enumerate() {
            if options.visible[index] {
                paint_columns(&mut cv, &columns[index], x0, y1, |v| y_of(v, index), s.color, false, scale, 1.0);
            }
        }
        if let Some(avg) = options.selected_average.filter(|v| v.is_finite() && *v >= 0.0) {
            let color = Rgb8Pixel { r: 99, g: 102, b: 241 };
            let y = y_of(avg, 2);
            let dash = (6.0 * scale).round().max(1.0) as usize;
            for x in (x0..=x1).step_by(dash * 2) {
                cv.hline(y, x as isize, (x + dash).min(x1) as isize, color);
            }
            let label = format!("{} W", format_axis(avg, 0.01));
            cv.text(x1 as isize - (8.0 * scale) as isize,
                (y - (10.0 * font_scale) as isize).max(y0 as isize + 3), &label, color, font_scale, 1);
        }
    }
    cv.clip = None;
    let marker_dash = (5.0 * scale).round().max(1.0) as usize;
    let marker_period = marker_dash + (4.0 * scale).round().max(1.0) as usize;
    let dashed_vline = |cv: &mut Canvas<'_>, x: isize, dash: usize, period: usize, color: Rgb8Pixel| {
        for y in (y0..=y1).step_by(period.max(1)) {
            cv.vline(x, y as isize, (y + dash).min(y1) as isize, color);
        }
    };
    if let Some(t) = marker_t.filter(|t| t.is_finite() && *t >= tmin && *t <= tmax) {
        let color = options.marker_color.unwrap_or(Rgb8Pixel { r: 37, g: 99, b: 235 });
        let x = x_of(t);
        dashed_vline(&mut cv, x, marker_dash, marker_period, color);
        if !options.marker_label.is_empty() {
            let pad = (6.0 * font_scale).round().max(3.0) as isize;
            let label_width = text_width(&options.marker_label, font_scale).max(1);
            let box_width = label_width + pad * 2;
            let box_height = (18.0 * font_scale).round().max(12.0) as usize;
            let box_x = if x + box_width > x1 as isize {
                (x - box_width).max(x0 as isize)
            } else { x };
            let box_y = y0 as isize + (6.0 * scale) as isize;
            cv.fill_rounded_rect(box_x, box_y, box_width as usize, box_height, (4.0 * scale).round() as isize, color);
            cv.text(box_x + pad, box_y + (2.0 * scale) as isize,
                &options.marker_label, WHITE, font_scale, 0);
        }
    }
    if let Some(t) = hover_t.filter(|t| t.is_finite() && *t >= tmin && *t <= tmax) {
        dashed_vline(&mut cv, x_of(t), (4.0 * scale).round().max(1.0) as usize,
            (7.0 * scale).round().max(2.0) as usize, Rgb8Pixel { r: 90, g: 100, b: 120 });
    }
    if !empty_hint {
        if let Some(t) = hover_t.filter(|t| t.is_finite() && *t >= tmin && *t <= tmax) {
            for (index, s) in series.iter().take(6).enumerate() {
                if !options.visible[index] || s.points.is_empty() { continue; }
                let at = s.points.partition_point(|p| p.t < t as f64).min(s.points.len() - 1);
                let at = if at > 0 && (s.points[at - 1].t - t as f64).abs() < (s.points[at].t - t as f64).abs() { at - 1 } else { at };
                let value = (s.value)(&s.points[at]);
                if value.is_finite() {
                    cv.ring(x_of(t), y_of(value, index), (3.6 * scale).round() as isize,
                        (1.5 * scale).round().max(1.0) as isize, s.color);
                }
            }
        }
    }
    // x86 区间测量：按时间排序后 P0 青 / P1 红，两点之间铺浅青底；同点时仅 P0。
    let mut measure: Vec<f32> = [measure_a_t, measure_b_t].into_iter().flatten()
        .filter(|t| t.is_finite() && *t >= tmin && *t <= tmax).collect();
    measure.sort_by(f32::total_cmp);
    if let Some(&first) = measure.first() {
        if let Some(&last) = measure.get(1).filter(|last| **last > first) {
            let (xa, xb) = (x_of(first), x_of(last));
            cv.clip = Some((x0 as isize, y0 as isize, x1 as isize, y1 as isize));
            for x in xa..=xb {
                cv.blend_vline(x, y0 as isize, y1 as isize,
                    Rgb8Pixel { r: 15, g: 157, b: 143 }, 0.09);
            }
            cv.clip = None;
        }
        for (index, (t, label, color)) in [
            (first, "P0", Rgb8Pixel { r: 8, g: 145, b: 178 }),
            (measure.get(1).copied().unwrap_or(first), "P1", Rgb8Pixel { r: 220, g: 38, b: 38 }),
        ].into_iter().enumerate() {
            if index == 1 && measure.get(1).is_none_or(|last| *last <= first) { continue; }
            let x = x_of(t);
            dashed_vline(&mut cv, x, marker_dash, marker_period, color);
            cv.text(x + (4.0 * scale) as isize, y0 as isize + (7.0 * font_scale) as isize,
                label, color, font_scale, 0);
        }
    }
    let mut tops = [None; 6];
    for index in 0..series.len().min(6) {
        if options.visible[index] { tops[index] = Some(axes[index].0); }
    }
    let mut pb = SharedPixelBuffer::<Rgb8Pixel>::new(w as u32, h as u32);
    pb.make_mut_slice().copy_from_slice(&buf);
    (pb, tops)
}

#[derive(Clone, Copy)]
struct Column {
    min: f32,
    max: f32,
    first: f32,
    last: f32,
    first_run: usize,
    last_run: usize,
}

impl Default for Column {
    fn default() -> Self {
        Self { min: f32::INFINITY, max: f32::NEG_INFINITY, first: 0.0, last: 0.0, first_run: 0, last_run: 0 }
    }
}

impl Column {
    fn add(&mut self, value: f32, run: usize) {
        if !self.min.is_finite() { self.first = value; self.first_run = run; }
        self.min = self.min.min(value);
        self.max = self.max.max(value);
        self.last = value;
        self.last_run = run;
    }
}

/// Emit only visible points, inserting the two viewport intersections before
/// reducing to columns. Invalid samples break the path instead of joining it.
fn visible_samples(s: &Series<'_>, a: f32, b: f32, mut visit: impl FnMut(Option<(f32, f32)>)) {
    let mut previous: Option<(f32, f32)> = None;
    for (t, value) in s.samples() {
        if !t.is_finite() || !value.is_finite() {
            visit(None);
            previous = None;
            continue;
        }
        if let Some((pt, pv)) = previous {
            if t < pt { visit(None); }
            if t > pt {
                let interpolate = |at: f32| (pv as f64 + (value as f64 - pv as f64)
                    * (at as f64 - pt as f64) / (t as f64 - pt as f64)) as f32;
                if pt < a && t >= a { visit(Some((a, interpolate(a)))); }
                if pt <= b && t > b { visit(Some((b, interpolate(b)))); }
            }
        }
        if t >= a && t <= b { visit(Some((t, value))); }
        previous = Some((t, value));
    }
}

fn paint_columns(cv: &mut Canvas<'_>, columns: &[Column], x0: usize, y1: usize,
    y_of: impl Fn(f32) -> isize, color: Rgb8Pixel, fill: bool, scale: f32, alpha: f32) {
    let thickness = (1.5 * scale).round().max(1.0) as isize;
    if fill {
        // Build the top boundary first and blend each screen column at most once.
        // The old code blended an interpolated segment and then the column envelope
        // again at sample columns: with alpha .10 that produced one darker vertical
        // stripe per sample column (very visible after zooming into sparse data).
        let mut top: Vec<Option<isize>> = vec![None; columns.len()];
        let mut previous: Option<(usize, f32, usize)> = None;
        for (x, col) in columns.iter().enumerate() {
            // Empty screen columns between sparse samples must be bridged;
            // genuine invalid samples are marked by different run ids below.
            if !col.min.is_finite() { continue; }
            if let Some((px, previous_last, previous_run)) = previous {
                if previous_run == col.first_run && x > px {
                    for xx in px + 1..=x {
                        let ratio = (xx - px) as f64 / (x - px) as f64;
                        let value = (previous_last as f64
                            + (col.first as f64 - previous_last as f64) * ratio) as f32;
                        let y = y_of(value);
                        top[xx] = Some(top[xx].map_or(y, |old| old.min(y)));
                    }
                }
            }
            let y_peak = y_of(col.max);
            top[x] = Some(top[x].map_or(y_peak, |old| old.min(y_peak)));
            previous = Some((x, col.last, col.last_run));
        }
        for (x, y_top) in top.into_iter().enumerate() {
            let Some(y_top) = y_top else { continue; };
            if alpha >= 1.0 { cv.vline((x0 + x) as isize, y_top, y1 as isize, color); }
            else { cv.blend_vline((x0 + x) as isize, y_top, y1 as isize, color, alpha); }
        }
        return;
    }
    let mut previous: Option<(usize, &Column)> = None;
    for (x, col) in columns.iter().enumerate() {
        if !col.min.is_finite() { continue; }
        if let Some((px, prev)) = previous {
            if prev.last_run == col.first_run {
                for offset in 0..thickness {
                    cv.line((x0 + px) as isize, y_of(prev.last) + offset,
                        (x0 + x) as isize, y_of(col.first) + offset, color);
                }
            }
        }
        let y_hi = y_of(col.max);
        let y_lo = y_of(col.min) + thickness - 1;
        cv.vline((x0 + x) as isize, y_hi, y_lo, color);
        previous = Some((x, col));
    }
}

fn nice_step(range: f32, target: f32) -> f32 {
    let raw = range.abs() / target.max(1.0);
    if !raw.is_finite() || raw <= 0.0 { return 1.0; }
    let power = 10.0f32.powf(raw.log10().floor());
    let fraction = raw / power;
    let multiplier = [1.0f32, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0]
        .into_iter().find(|step| fraction <= *step + 1e-6).unwrap_or(10.0);
    multiplier * power
}

fn nice_axis(peak: f32) -> (f32, f32) {
    let raw_top = if peak.is_finite() && peak > 0.0 { peak.max(1e-6) } else { 1.0 };
    let step = nice_step(raw_top, 4.0);
    (((raw_top as f64 / step as f64 - 1e-6).ceil() as f32 * step).max(step), step)
}

fn format_axis(value: f32, step: f32) -> String {
    let digits = (0..=6).find(|&digits| {
        let scaled = step as f64 * 10f64.powi(digits);
        (scaled - scaled.round()).abs() < 1e-5
    }).unwrap_or(6) as usize;
    if value.abs() >= 100_000.0 { format!("{:.0}k", value / 1000.0) }
    else { format!("{:.*}", digits, if value.abs() < step * 0.001 { 0.0 } else { value }) }
}

/// x86 Windows 的轴刻度格式：>=100 整数，>=1 保留 1 位，<1 保留 2 位。
fn format_axis_x86(value: f32) -> String {
    let magnitude = value.abs();
    if magnitude >= 100.0 { format!("{value:.0}") }
    else if magnitude >= 1.0 { format!("{value:.1}") }
    else { format!("{value:.2}") }
}

/// x86 `#axinfo`：按 SERIES 顺序列出可见轴上限，如“电压 32.0 V · 电流 6.0 A …”。
pub fn axis_footer(tops: &[Option<f32>; 6]) -> String {
    let names = ["电压", "电流", "功率", "能量", "容量", "温度"];
    let units = ["V", "A", "W", "Wh", "Ah", "℃"];
    [0usize, 1, 2, 4, 3, 5].into_iter().filter_map(|index| {
        let top = tops[index]?;
        Some(format!("{} {} {}", names[index], format_axis_x86(top), units[index]))
    }).collect::<Vec<_>>().join(" · ")
}

fn time_ticks(a: f32, b: f32, width: usize, font_scale: f32) -> (Vec<f32>, f32) {
    let span = b as f64 - a as f64;
    let mut step = nice_step(span as f32, 7.0).max(0.001);
    for _ in 0..12 {
        let label_width = text_width(&format_time(b, step), font_scale).max(1) as f32;
        let count = (width as f32 / (label_width + 14.0 * font_scale)).clamp(1.0, 7.0);
        let needed = nice_step(span as f32, count).max(0.001);
        if needed <= step * 1.001 { break; }
        step = needed;
    }
    let first = (a as f64 / step as f64 - 1e-6).ceil();
    let count = (span / step as f64).ceil().min(100.0) as usize + 2;
    let ticks = (0..count).map(|i| ((first + i as f64) * step as f64) as f32)
        .filter(|v| *v >= a && *v <= b).collect();
    (ticks, step)
}

fn format_time(seconds: f32, step: f32) -> String {
    let digits = if step < 1.0 { (-step.log10().floor()).clamp(1.0, 3.0) as usize } else { 0 };
    let factor = 10u64.pow(digits as u32);
    // x86 fmtT 对整秒刻度向下取整（15s 窗/2.5s 步长 → 0,2,5,7…）。
    // 仅在亚秒窗口保留小数，避免标签重复。
    let rounded = if digits == 0 {
        seconds.max(0.0).floor() as u64
    } else {
        (seconds.max(0.0) as f64 * factor as f64).round() as u64
    };
    let seconds = rounded / factor;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    let mut label = if hours > 0 { format!("{}:{:02}:{:02}", hours, minutes, secs) }
        else { format!("{:02}:{:02}", minutes, secs) };
    if digits > 0 { label.push_str(&format!(".{:0width$}", rounded % factor, width = digits)); }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: f64, value: f32) -> Point {
        Point { t, v: value, i: value, p: value, ah: value, wh: value,
            temp: 0.0, dp: 0.0, dm: 0.0, cc1: 0.0, cc2: 0.0, phone_power: 0.0 }
    }

    #[test]
    fn ah_and_signed_temperature_render_as_independent_series() {
        let mut pts = [sample(0.0, 1.0), sample(5.0, 2.0), sample(10.0, 3.0)];
        pts[0].ah = 0.01; pts[1].ah = 0.02; pts[2].ah = 0.03;
        pts[0].temp = -10.0; pts[1].temp = 20.0; pts[2].temp = -5.0;
        let colors = [
            Rgb8Pixel { r: 192, g: 57, b: 43 }, Rgb8Pixel { r: 29, g: 111, b: 242 },
            Rgb8Pixel { r: 232, g: 137, b: 26 }, Rgb8Pixel { r: 15, g: 157, b: 143 },
            Rgb8Pixel { r: 132, g: 90, b: 190 }, Rgb8Pixel { r: 72, g: 150, b: 91 },
        ];
        let series = [
            Series { color: colors[0], points: &pts, value: |p| p.v },
            Series { color: colors[1], points: &pts, value: |p| p.i },
            Series { color: colors[2], points: &pts, value: |p| p.p },
            Series { color: colors[3], points: &pts, value: |p| p.wh },
            Series { color: colors[4], points: &pts, value: |p| p.ah },
            Series { color: colors[5], points: &pts, value: |p| p.temp },
        ];
        let options = PlotOptions { visible: [false, false, false, false, true, true], ..PlotOptions::default() };
        let image = render_with_options(900, 340, &series, 0.0, 10.0, false, None, None, None, None, &options);
        let drawn = |color| image.as_slice().iter().any(|pixel| *pixel == color);
        assert!(drawn(colors[4]), "Ah 应绘制独立曲线");
        assert!(drawn(colors[5]), "温度应绘制独立曲线");
        assert!(!drawn(colors[0]), "隐藏电压不应出现");
        assert_ne!(glyph('°'), [0; 7]);
        assert_ne!(glyph('C'), [0; 7]);
    }

    fn px(b: &SharedPixelBuffer<Rgb8Pixel>, x: usize, y: usize) -> Rgb8Pixel {
        let s = b.as_slice();
        s[y * b.width() as usize + x]
    }

    #[test]
    fn empty_plot_is_white_with_grid() {
        let b = render(200, 100, &[], 0.0, 10.0, true, None, None);
        assert_eq!(b.width(), 200);
        assert_eq!(b.height(), 100);
        // 角上应是白色（不与网格重叠）
        assert_eq!(px(&b, 3, 3), WHITE);
    }

    #[test]
    fn flat_series_draws_horizontal_line() {
        // 全 0V 的平线也必须画出来（否则空载时看不出在收数据）
        let pts = (0..100).map(|i| sample(i as f64 * 0.1, 0.0)).collect::<Vec<_>>();
        let s = Series {
            color: Rgb8Pixel { r: 22, g: 163, b: 74 },
            points: &pts,
            value: |p| p.v,
        };
        let b = render(300, 120, &[s], 0.0, 10.0, false, None, None);
        let (left, right) = plot_x_bounds(300, 1.0);
        let green = (left..right).filter(|&x| {
            let p = px(&b, x, 81);
            p.g > 120 && p.r < 80 && p.b < 100
        }).count();
        assert!(green > (right - left) * 9 / 10, "0V 平线必须连续可见");
    }

    #[test]
    fn rising_series_uses_full_height() {
        let pts = (0..50).map(|i| sample(i as f64 * 0.2, i as f32)).collect::<Vec<_>>();
        let s = Series {
            color: Rgb8Pixel { r: 220, g: 38, b: 38 },
            points: &pts,
            value: |p| p.v,
        };
        let b = render(200, 100, &[s], 0.0, 10.0, false, None, None);
        // Sample within the plot, excluding the independently drawn axis labels.
        let red_at = |x: usize, y: usize| {
            let p = px(&b, x, y);
            p.r > 150 && p.g < 100
        };
        let (left, right) = plot_x_bounds(200, 1.0);
        let any_left = (24..70).any(|y| red_at(left + 5, y));
        let any_right = (24..70).any(|y| red_at(right - 5, y));
        assert!(any_left, "左侧应有曲线");
        assert!(any_right, "右侧应有曲线");
    }

    #[test]
    fn dense_series_does_not_panic() {
        let pts = (0..50_000).map(|i| sample(i as f64 / 5000.0, (i % 7) as f32)).collect::<Vec<_>>();
        let s = Series { color: Rgb8Pixel { r: 0, g: 0, b: 255 }, points: &pts, value: |p| p.v };
        let b = render(800, 300, &[s], 0.0, 10.0, false, None, None);
        assert_eq!(b.width(), 800);
    }

    #[test]
    fn interval_marker_glyphs_are_defined() {
        assert_ne!(glyph('P'), [0; 7]);
        assert_ne!(glyph('0'), [0; 7]);
        assert_ne!(glyph('1'), [0; 7]);
        assert!(chart_font().is_some(), "system sans-serif font should load for anti-aliased labels");
    }

    #[test]
    fn viewport_edges_interpolate_without_visible_samples() {
        let pts = [sample(0.0, 0.0), sample(10.0, 20.0)];
        let s = Series { color: WHITE, points: &pts, value: |p| p.v };
        let mut visible = Vec::new();
        visible_samples(&s, 2.0, 8.0, |point| { if let Some(point) = point { visible.push(point); } });
        assert_eq!(visible, vec![(2.0, 4.0), (8.0, 16.0)]);
    }

    #[test]
    fn invalid_samples_break_interpolation() {
        let pts = [sample(0.0, 1.0), sample(5.0, f32::NAN), sample(10.0, 2.0)];
        let s = Series { color: WHITE, points: &pts, value: |p| p.v };
        let mut visible = Vec::new();
        visible_samples(&s, 2.0, 8.0, |point| { if let Some(point) = point { visible.push(point); } });
        assert!(visible.is_empty());
    }

    #[test]
    fn sparse_power_fill_is_continuous_and_toggleable() {
        let pts = [sample(0.0, 4.0), sample(10.0, 8.0)];
        let series = (0..4).map(|_| Series { color: Rgb8Pixel { r: 232, g: 137, b: 26 }, points: &pts, value: |p| p.p }).collect::<Vec<_>>();
        let mut options = PlotOptions { visible: [false, false, true, false, false, false], ..PlotOptions::default() };
        let filled = render_with_options(900, 340, &series, 2.0, 8.0, false, None, None, None, None, &options);
        options.fill_power = false;
        let unfilled = render_with_options(900, 340, &series, 2.0, 8.0, false, None, None, None, None, &options);
        let (left, right) = plot_x_bounds(900, 1.0);
        for x in left + 1..right {
            // Vertical time-grid lines intentionally remain visible over the fill.
            if px(&unfilled, x, 280) == GRID { continue; }
            assert_eq!(px(&filled, x, 280), Rgb8Pixel { r: 252, g: 233, b: 233 },
                "x={x} left={left} right={right} actual={:?}", px(&filled, x, 280));
            assert_eq!(px(&unfilled, x, 280), WHITE);
        }
    }

    #[test]
    fn zoomed_power_area_does_not_double_blend_sample_column_stripes() {
        // 1 sample per ~90 screen px: the old double blend at sample columns produced
        // visible vertical stripes after zooming into a few seconds.
        let pts: Vec<Point> = (0..=10).map(|i| sample(i as f64, 1.0)).collect();
        let series = (0..3).map(|_| Series {
            color: Rgb8Pixel { r: 232, g: 137, b: 26 }, points: &pts, value: |p| p.p,
        }).collect::<Vec<_>>();
        let options = PlotOptions { visible: [false, false, true, false, false, false],
            ..PlotOptions::default() };
        let img = render_with_options(900, 340, &series, 0.0, 10.0, false, None, None, None, None, &options);
        let unfilled = render_with_options(900, 340, &series, 0.0, 10.0, false, None, None, None, None,
            &PlotOptions { fill_power: false, ..options });
        let (left, right) = plot_x_bounds(900, 1.0);
        let blended = Rgb8Pixel { r: 252, g: 233, b: 233 };
        for x in left + 1..right {
            let color = px(&img, x, 280);
            if px(&unfilled, x, 280) != WHITE { continue; }
            assert_eq!(color, blended, "column {x} must use exactly one .10 alpha fill, not a darker stripe (actual={color:?}, left={left}, right={right})");
        }
    }

    #[test]
    fn hidden_series_removes_axes_curve_and_area() {
        let pts = [sample(0.0, 1.0), sample(10.0, 2.0)];
        let series = [Series { color: Rgb8Pixel { r: 192, g: 57, b: 43 }, points: &pts, value: |p| p.v }];
        let options = PlotOptions { visible: [false; 6], ..PlotOptions::default() };
        let hidden = render_with_options(900, 340, &series, 0.0, 10.0, false, None, None, None, None, &options);
        assert!(!hidden.as_slice().iter().any(|p| *p == series[0].color));
    }

    #[test]
    fn dpi_scales_plot_geometry() {
        let normal = plot_x_bounds(1200, 1.0);
        let double = plot_x_bounds(2400, 2.0);
        assert_eq!(normal.0 * 2, double.0);
        assert!((normal.1 * 2) as isize - double.1 as isize <= 1);
        for w in [32, 100, 400, 1200] {
            let (left, right) = plot_x_bounds(w, 2.0);
            assert!(left < right && right < w);
        }
    }

    #[test]
    fn short_time_ticks_have_unique_labels() {
        let (ticks, step) = time_ticks(61.0, 61.5, 700, 1.5);
        let labels = ticks.iter().map(|&t| format_time(t, step)).collect::<Vec<_>>();
        assert!(labels.len() > 1);
        assert!(labels.windows(2).all(|pair| pair[0] != pair[1]));
        assert!(labels.iter().all(|label| label.contains('.')));
        assert_eq!(format_time(8070.0, 1000.0), "2:14:30");
    }

    #[test]
    fn nice_axes_keep_decimal_steps_and_zero_fallback() {
        assert_eq!(nice_axis(0.0), (1.0, 0.25));
        assert_eq!(nice_axis(12.0), (12.0, 3.0));
        assert_eq!(format_axis(2.5, 2.5), "2.5");
        assert_eq!(format_axis(0.25, 0.25), "0.25");
    }

    #[test]
    fn values_and_strokes_stay_inside_plot() {
        let pts = [sample(0.0, -1e30), sample(5.0, 1e30), sample(10.0, f32::INFINITY)];
        let color = Rgb8Pixel { r: 3, g: 4, b: 5 };
        let series = [Series { color, points: &pts, value: |p| p.v }];
        let b = render(900, 340, &series, 0.0, 10.0, false, None, None);
        let (left, right) = plot_x_bounds(900, 1.0);
        for x in left..=right {
            assert!((0..30).all(|y| px(&b, x, y) != color));
            assert!((300..340).all(|y| px(&b, x, y) != color));
        }
    }

    #[test]
    fn x86_defaults_show_voltage_current_power_and_dynamic_axis_margins() {
        let options = PlotOptions::default();
        assert_eq!(options.visible, [true, true, true, false, false, false]);
        let (left, right) = plot_x_bounds_for(1200, 1.0, &options.visible);
        assert_eq!(left, 120, "16 + two left axes * 52");
        assert_eq!(right, 1200 - 1 - 68, "16 + one right axis * 52");
        let all = [true; 6];
        assert_eq!(plot_x_bounds_for(1200, 1.0, &all), (172, 1200 - 1 - 172));
        assert!(axis_is_left(0) && axis_is_left(1) && axis_is_left(5));
        assert!(!axis_is_left(2) && !axis_is_left(3) && !axis_is_left(4));
        // 刻度固定一位小数/两位小数，与 x86 fmtAx 一致。
        assert_eq!(format_axis_x86(12.0), "12.0");
        assert_eq!(format_axis_x86(5.0), "5.0");
        assert_eq!(format_axis_x86(0.25), "0.25");
        assert_eq!(format_axis_x86(160.0), "160");
        let footer = axis_footer(&[Some(30.0), Some(5.0), Some(150.0), None, None, None]);
        assert_eq!(footer, "电压 30.0 V · 电流 5.0 A · 功率 150 W");
        let all = axis_footer(&[Some(30.0), Some(5.0), Some(150.0), Some(100.0), Some(5.0), Some(60.0)]);
        assert_eq!(all, "电压 30.0 V · 电流 5.0 A · 功率 150 W · 容量 5.0 Ah · 能量 100 Wh · 温度 60.0 ℃");
    }

    #[test]
    fn x86_whole_second_ticks_floor_time_labels() {
        let (_, step) = time_ticks(0.0, 15.0, 700, 1.5);
        assert_eq!(step, 2.5);
        let labels: Vec<String> = time_ticks(0.0, 15.0, 700, 1.5).0.into_iter()
            .map(|t| format_time(t, step)).collect();
        assert_eq!(labels, vec!["00:00", "00:02", "00:05", "00:07", "00:10", "00:12", "00:15"]);
        assert_eq!(format_time(65.9, 1000.0), "01:05");
    }

    #[test]
    fn measurement_lines_sort_p0_left_and_use_x86_colors() {
        let pts = [sample(0.0, 1.0), sample(10.0, 2.0)];
        let s = Series { color: Rgb8Pixel { r: 120, g: 120, b: 120 }, points: &pts, value: |p| p.v };
        let options = PlotOptions { visible: [true, false, false, false, false, false], ..PlotOptions::default() };
        // 故意反序传入：x86 仍以较小时间为 P0（青），较大为 P1（红）。
        let img = render_with_options(600, 300, std::slice::from_ref(&s), 0.0, 10.0, false, None, None,
            Some(10.0), Some(2.0), &options);
        let count = |c: Rgb8Pixel| img.as_slice().iter().filter(|p| **p == c).count();
        assert!(count(Rgb8Pixel { r: 8, g: 145, b: 178 }) > 5, "P0 cyan");
        assert!(count(Rgb8Pixel { r: 220, g: 38, b: 38 }) > 5, "P1 red");
        let same = render_with_options(600, 300, std::slice::from_ref(&s), 0.0, 10.0, false, None, None,
            Some(5.0), Some(5.0), &options);
        assert!(same.as_slice().iter().any(|p| *p == Rgb8Pixel { r: 8, g: 145, b: 178 }));
        assert!(!same.as_slice().iter().any(|p| *p == Rgb8Pixel { r: 220, g: 38, b: 38 }));
    }

    #[test]
    fn overview_draws_power_outline_and_selected_window_handles() {
        let pts: Vec<Point> = (0..100).map(|i| {
            let mut p = sample(i as f64 * 0.5, (i % 10) as f32);
            p.p = (i % 20) as f32 + 1.0;
            p
        }).collect();
        let img = render_overview(400, 56, &pts, (10.0, 30.0));
        assert_eq!((img.width(), img.height()), (400, 56));
        let blue = Rgb8Pixel { r: 37, g: 99, b: 235 };
        let blue_count = img.as_slice().iter().filter(|p| **p == blue).count();
        assert!(blue_count > 50, "selected window border/handles must be visible");
        let empty = render_overview(400, 56, &[], (0.0, 60.0));
        assert_eq!((empty.width(), empty.height()), (400, 56));
        assert!(!empty.as_slice().iter().any(|p| *p == blue));
    }

    #[test]
    fn data_line_mini_draws_four_recorded_voltages_and_synced_hover_cursor() {
        let mut pts = [sample(0.0, 5.0), sample(5.0, 5.0), sample(10.0, 5.0)];
        pts[0].dp = 0.40; pts[1].dp = 0.42; pts[2].dp = 0.41;
        pts[0].dm = 0.10; pts[1].dm = 0.12; pts[2].dm = 0.11;
        pts[0].cc1 = 1.60; pts[1].cc1 = 1.63; pts[2].cc1 = 1.62;
        pts[0].cc2 = 0.0; pts[1].cc2 = 0.0; pts[2].cc2 = 0.0;
        let plain = render_data_line_mini(&pts, 0.0, 10.0, None, 400, 80, 1.0);
        let hover = render_data_line_mini(&pts, 0.0, 10.0, Some(5.0), 400, 80, 1.0);
        assert_eq!((hover.width(), hover.height()), (400, 80));
        assert_ne!(plain.as_slice(), hover.as_slice(), "hover adds a vertical cursor and sample markers");
        for color in [
            Rgb8Pixel { r: 37, g: 99, b: 235 }, Rgb8Pixel { r: 217, g: 119, b: 6 },
            Rgb8Pixel { r: 15, g: 157, b: 143 }, Rgb8Pixel { r: 124, g: 58, b: 237 },
        ] {
            assert!(plain.as_slice().iter().any(|p| *p == color), "four D+/D−/CC colors must be drawn");
        }
        assert!(hover.as_slice().iter().any(|p| *p == Rgb8Pixel { r: 107, g: 114, b: 128 }));
        let empty = render_data_line_mini(&[], 0.0, 10.0, None, 400, 80, 1.0);
        assert!(!empty.as_slice().iter().any(|p| *p == Rgb8Pixel { r: 37, g: 99, b: 235 }));
    }

    #[test]
    fn data_line_mini_uses_independent_adaptive_axes_for_data_and_cc_pairs() {
        let mut pts = [sample(0.0, 5.0), sample(10.0, 5.0)];
        pts[0].dp = 0.45; pts[1].dp = 0.45;
        pts[0].dm = 0.32; pts[1].dm = 0.32;
        pts[0].cc1 = 2.70; pts[1].cc1 = 2.70;
        pts[0].cc2 = 1.10; pts[1].cc2 = 1.10;
        let (data_top, cc_top) = data_line_axis_tops(&pts, 0.0, 10.0);
        assert!((0.45..=0.6).contains(&data_top), "D+/D− range follows the data-line pair");
        assert!((2.7..=3.5).contains(&cc_top), "CC1/CC2 range follows the CC pair");
        assert!(cc_top > data_top * 4.0, "the two voltage pairs use independent vertical scales");
        let image = render_data_line_mini(&pts, 0.0, 10.0, None, 400, 80, 1.0);
        assert_eq!((image.width(), image.height()), (400, 80));
        assert!(image.as_slice().iter().any(|pixel| *pixel == Rgb8Pixel { r: 37, g: 99, b: 235 }));
        assert!(image.as_slice().iter().any(|pixel| *pixel == Rgb8Pixel { r: 124, g: 58, b: 237 }));
    }

    #[test]
    fn selected_metric_marker_renders_series_colored_label_chip() {
        let pts = [sample(0.0, 1.0), sample(10.0, 1.0)];
        let series = [Series { color: Rgb8Pixel { r: 22, g: 163, b: 74 }, points: &pts, value: |p| p.v }];
        let marker_color = Rgb8Pixel { r: 220, g: 38, b: 38 };
        let options = PlotOptions {
            marker_label: "最高电压 12.04 V · 00:05".into(),
            marker_color: Some(marker_color),
            ..PlotOptions::default()
        };
        let image = render_with_options(640, 300, &series, 0.0, 10.0, false, None,
            Some(5.0), None, None, &options);
        let color_pixels = image.as_slice().iter().filter(|pixel| **pixel == marker_color).count();
        assert!(color_pixels > 500, "the colored tag chip is larger than the dashed guide alone");
    }
}
