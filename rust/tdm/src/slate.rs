// SPDX-License-Identifier: MIT
//! The "No signal" slate and the AirPlay "Now playing" screen, drawn in
//! software on an XRGB8888 canvas.

use fontdue::{Font, FontSettings};

const FONT_DIRS: [&str; 2] = ["/usr/share/fonts/dejavu/", "/usr/share/fonts/truetype/dejavu/"];

pub struct Canvas {
    pub px: Vec<u32>,
    pub w: i32,
    pub h: i32,
    /// A picture of the canvas's size behind everything drawn (see
    /// backdrop); the gradient otherwise.
    pub backdrop: Option<Image>,
    /// No background at all: what is drawn keeps its alpha (premultiplied),
    /// a layer to lay over pictures.
    pub transparent: bool,
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Canvas {
        Canvas { px: vec![0; (w.max(0) * h.max(0)) as usize], w, h, backdrop: None, transparent: false }
    }

    /// The pixels as a layer file: u32 width, u32 height (little-endian),
    /// then premultiplied BGRA rows.
    pub fn layer(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.px.len() * 4);
        out.extend_from_slice(&(self.w as u32).to_le_bytes());
        out.extend_from_slice(&(self.h as u32).to_le_bytes());
        for &v in &self.px {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// Binary PPM, for `tdm --render`.
    pub fn ppm(&self) -> Vec<u8> {
        let mut out = format!("P6\n{} {}\n255\n", self.w, self.h).into_bytes();
        out.reserve(self.px.len() * 3);
        for &v in &self.px {
            out.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8, v as u8]);
        }
        out
    }
}

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r << 16 | g << 8 | b
}

const WHITE: u32 = rgb(0xf2, 0xf4, 0xf7);
const ACCENT: u32 = rgb(0x5a, 0xc8, 0xfa);
const MUTED: u32 = rgb(0x8a, 0x96, 0xa8);

/// `src` (opaque) over `dst` at coverage `a`, alpha included: on a
/// transparent canvas the result is premultiplied.
fn blend(dst: u32, src: u32, a: u32) -> u32 {
    let src = src | 0xff00_0000;
    let ch = |s: u32| ((src >> s & 0xff) * a + (dst >> s & 0xff) * (255 - a)) / 255;
    ch(24) << 24 | ch(16) << 16 | ch(8) << 8 | ch(0)
}

/// The backdrop, or a vertical gradient, slightly lighter towards the
/// centre.
fn fill_background(c: &mut Canvas) {
    if c.transparent {
        c.px.fill(0);
        return;
    }
    if let Some(b) = c.backdrop.take() {
        if (b.w, b.h) == (c.w, c.h) {
            c.px.copy_from_slice(&b.px);
            c.backdrop = Some(b);
            return;
        }
    }
    for y in 0..c.h {
        let t = y as f64 / (c.h - 1).max(1) as f64;
        let lift = (1.0 - 4.0 * (t - 0.45) * (t - 0.45)).max(0.0);
        let v = rgb(14 + (10.0 * lift) as u32, 18 + (14.0 * lift) as u32, 26 + (20.0 * lift) as u32);
        let row = (y * c.w) as usize;
        c.px[row..row + c.w as usize].fill(v);
    }
}

fn fill_rect(c: &mut Canvas, x0: i32, y0: i32, w: i32, h: i32, color: u32, a: u32) {
    for y in y0.max(0)..(y0 + h).min(c.h) {
        for x in x0.max(0)..(x0 + w).min(c.w) {
            let p = &mut c.px[(y * c.w + x) as usize];
            *p = blend(*p, color, a);
        }
    }
}

pub struct Fonts {
    bold: Font,
    regular: Font,
    light: Font,
}

fn load_font(name: &str) -> Option<Font> {
    FONT_DIRS.iter().find_map(|dir| {
        let data = std::fs::read(format!("{dir}{name}")).ok()?;
        Font::from_bytes(data, FontSettings::default()).ok()
    })
}

impl Fonts {
    pub fn load() -> Result<Fonts, String> {
        let bold = load_font("DejaVuSans-Bold.ttf").ok_or("font DejaVuSans-Bold.ttf missing")?;
        let regular = load_font("DejaVuSans.ttf").ok_or("font DejaVuSans.ttf missing")?;
        let light = load_font("DejaVuSans-ExtraLight.ttf").unwrap_or_else(|| regular.clone());
        Ok(Fonts { bold, regular, light })
    }
}

fn text_width(font: &Font, size: i32, s: &str) -> i32 {
    s.chars().map(|ch| font.metrics(ch, size as f32).advance_width).sum::<f32>().round() as i32
}

/// Text; over a backdrop with a soft shadow under it, so it stays
/// readable on a bright picture.
fn draw_text(c: &mut Canvas, font: &Font, size: i32, x: i32, baseline: i32, color: u32, s: &str) {
    if c.backdrop.is_some() || c.transparent {
        let d = (size / 20).max(2);
        for (dx, dy, a) in [(d, d, 110), (d / 2, d / 2, 90), (0, d, 60)] {
            draw_glyphs(c, font, size, x + dx, baseline + dy, 0, a, s);
        }
    }
    draw_glyphs(c, font, size, x, baseline, color, 255, s);
}

/// `s` in `color` at `alpha` (0-255) of each glyph's coverage.
#[allow(clippy::too_many_arguments)]
fn draw_glyphs(c: &mut Canvas, font: &Font, size: i32, x: i32, baseline: i32, color: u32, alpha: u32, s: &str) {
    let mut pen = x as f32;
    for ch in s.chars() {
        let (m, bitmap) = font.rasterize(ch, size as f32);
        let gx = (pen + m.xmin as f32).round() as i32;
        let gy = baseline - (m.height as i32 + m.ymin);
        for row in 0..m.height as i32 {
            let y = gy + row;
            if y < 0 || y >= c.h {
                continue;
            }
            for col in 0..m.width as i32 {
                let xx = gx + col;
                let a = bitmap[(row * m.width as i32 + col) as usize] as u32 * alpha / 255;
                if xx >= 0 && xx < c.w && a != 0 {
                    let p = &mut c.px[(y * c.w + xx) as usize];
                    *p = blend(*p, color, a);
                }
            }
        }
        pen += m.advance_width;
    }
}

fn draw_centered(c: &mut Canvas, font: &Font, size: i32, baseline: i32, color: u32, s: &str) {
    let x = (c.w - text_width(font, size, s)) / 2;
    draw_text(c, font, size, x, baseline, color, s);
}

/// The layout unit: the height of a 16:9 area fitted to the canvas.
fn unit(c: &Canvas) -> i32 {
    c.h.min(c.w * 9 / 16)
}

/// The slate: a monitor with a "no input" slash, "No signal", the address
/// (or that there is none yet) and what to do.
pub fn render_slate(c: &mut Canvas, f: &Fonts, ip: Option<&str>) {
    let u = unit(c);
    fill_background(c);

    let (mw, mh, t) = (u * 16 / 100, u * 10 / 100, u / 200 + 1);
    let (mx, my) = ((c.w - mw) / 2, c.h * 26 / 100);
    fill_rect(c, mx, my, mw, t, MUTED, 200);
    fill_rect(c, mx, my + mh - t, mw, t, MUTED, 200);
    fill_rect(c, mx, my, t, mh, MUTED, 200);
    fill_rect(c, mx + mw - t, my, t, mh, MUTED, 200);
    fill_rect(c, mx + mw / 2 - t * 3, my + mh, t * 6, mh / 5, MUTED, 200);
    fill_rect(c, mx + mw / 2 - mw / 6, my + mh + mh / 5, mw / 3, t, MUTED, 200);
    for i in 0..mh * 6 / 10 {
        let (cx, cy) = (mx + mw / 2 - mh * 3 / 10 + i, my + mh * 2 / 10 + i);
        fill_rect(c, cx - t / 2, cy - t / 2, t + 1, t + 1, ACCENT, 230);
    }

    let (title, ipsz, line) = (u * 8 / 100, u * 6 / 100, u * 22 / 1000);
    let mut y = my + mh + mh / 5 + title * 2;
    draw_centered(c, &f.bold, title, y, WHITE, "No signal");

    y += ipsz * 2;
    let ip = ip.filter(|s| !s.is_empty());
    match ip {
        Some(ip) => draw_centered(c, &f.light, ipsz, y, ACCENT, ip),
        None => draw_centered(c, &f.light, ipsz, y, MUTED, "Waiting for network…"),
    }

    y += line * 4;
    if ip.is_some() {
        let (pre, tile, post) = ("On your Linux computer, turn on ", "iMac Display", " in Quick Settings");
        let w1 = text_width(&f.regular, line, pre);
        let w2 = text_width(&f.bold, line, tile);
        let w3 = text_width(&f.regular, line, post);
        let x = (c.w - w1 - w2 - w3) / 2;
        draw_text(c, &f.regular, line, x, y, MUTED, pre);
        draw_text(c, &f.bold, line, x + w1, y, WHITE, tile);
        draw_text(c, &f.regular, line, x + w1 + w2, y, MUTED, post);
        draw_centered(
            c,
            &f.regular,
            line,
            y + line * 2,
            MUTED,
            "or mirror an iPhone, iPad or Mac with AirPlay Screen Mirroring",
        );
    } else {
        draw_centered(c, &f.regular, line, y, MUTED, "Connect an Ethernet cable to this iMac");
    }
}

/// `s` cut to fit `max` pixels, ending in "…" when cut.
fn fit_text(font: &Font, size: i32, s: &str, max: i32) -> String {
    if text_width(font, size, s) <= max {
        return s.to_string();
    }
    let mut t: String = s.to_string();
    while !t.is_empty() && text_width(font, size, &format!("{t}…")) > max {
        t.pop();
    }
    format!("{}…", t.trim_end())
}

/// A decoded picture, XRGB8888.
pub struct Image {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u32>,
}

/// A JPEG (UxPlay's cover art); None for anything else, such as the 1x1
/// PNG it writes when a track has no cover.
pub fn decode_jpeg(data: &[u8]) -> Option<Image> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut d = zune_jpeg::JpegDecoder::new(data);
    let bytes = d.decode().ok()?;
    let info = d.info()?;
    let n = d.get_output_colorspace()?.num_components();
    let (w, h) = (info.width as i32, info.height as i32);
    if w == 0 || h == 0 || bytes.len() < (w * h) as usize * n {
        return None;
    }
    let px = bytes
        .chunks_exact(n)
        .take((w * h) as usize)
        .map(|p| if n >= 3 { rgb(p[0] as u32, p[1] as u32, p[2] as u32) } else { rgb(p[0] as u32, p[0] as u32, p[0] as u32) })
        .collect();
    Some(Image { w, h, px })
}

/// `img` scaled to cover `w` x `h` (cropped to fill, centred) and darkened
/// so that text stays readable over it: about 40 % as bright, a little
/// darker at the bottom and top.
pub fn backdrop(img: &Image, w: i32, h: i32) -> Image {
    let k = (w as f64 / img.w as f64).max(h as f64 / img.h as f64);
    let (ox, oy) = ((img.w as f64 * k - w as f64) / 2.0, (img.h as f64 * k - h as f64) / 2.0);
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        let sy = ((y as f64 + oy + 0.5) / k - 0.5).clamp(0.0, (img.h - 1) as f64);
        let (y0, fy) = (sy.floor() as i32, sy - sy.floor());
        let y1 = (y0 + 1).min(img.h - 1);
        let t = y as f64 / (h - 1).max(1) as f64;
        let shade = 0.4 - 0.12 * (2.0 * t - 1.0).powi(2);
        for x in 0..w {
            let sx = ((x as f64 + ox + 0.5) / k - 0.5).clamp(0.0, (img.w - 1) as f64);
            let (x0, fx) = (sx.floor() as i32, sx - sx.floor());
            let x1 = (x0 + 1).min(img.w - 1);
            let at = |xx: i32, yy: i32| img.px[(yy * img.w + xx) as usize];
            let (a, b, cc, dd) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
            let ch = |sh: u32| {
                let v = |p: u32| (p >> sh & 0xff) as f64;
                let top = v(a) * (1.0 - fx) + v(b) * fx;
                let bot = v(cc) * (1.0 - fx) + v(dd) * fx;
                ((top * (1.0 - fy) + bot * fy) * shade).round() as u32
            };
            px.push(rgb(ch(16), ch(8), ch(0)));
        }
    }
    Image { w, h, px }
}

/// `img` scaled (bilinear) into the square at (x0, y0) of side `s`.
fn draw_image(c: &mut Canvas, img: &Image, x0: i32, y0: i32, s: i32) {
    let at = |x: i32, y: i32| img.px[(y.clamp(0, img.h - 1) * img.w + x.clamp(0, img.w - 1)) as usize];
    for y in 0..s {
        let sy = (y as f64 + 0.5) * img.h as f64 / s as f64 - 0.5;
        let (y0i, fy) = (sy.floor() as i32, sy - sy.floor());
        for x in 0..s {
            let (cx, cy) = (x0 + x, y0 + y);
            if cx < 0 || cy < 0 || cx >= c.w || cy >= c.h {
                continue;
            }
            let sx = (x as f64 + 0.5) * img.w as f64 / s as f64 - 0.5;
            let (x0i, fx) = (sx.floor() as i32, sx - sx.floor());
            let ch = |sh: u32| {
                let v = |p: u32| (p >> sh & 0xff) as f64;
                let top = v(at(x0i, y0i)) * (1.0 - fx) + v(at(x0i + 1, y0i)) * fx;
                let bot = v(at(x0i, y0i + 1)) * (1.0 - fx) + v(at(x0i + 1, y0i + 1)) * fx;
                (top * (1.0 - fy) + bot * fy).round() as u32
            };
            c.px[(cy * c.w + cx) as usize] = 0xff00_0000 | rgb(ch(16), ch(8), ch(0));
        }
    }
}

/// What an AirPlay client plays on the iMac's speakers.
#[derive(Default)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: Option<Image>,
}

impl NowPlaying {
    /// From UxPlay's metadata text ("Title: …", "Artist: …", "Album: …").
    pub fn parse_metadata(&mut self, text: &str) {
        for line in text.trim_end_matches('\0').lines() {
            if let Some((k, v)) = line.split_once(": ") {
                let v = v.trim().to_string();
                match k.trim() {
                    "Title" => self.title = v,
                    "Artist" => self.artist = v,
                    "Album" => self.album = v,
                    _ => {}
                }
            }
        }
    }
}

/// "Now playing": the cover art and the track, artist and album beside it.
pub fn render_now_playing(c: &mut Canvas, f: &Fonts, np: &NowPlaying) {
    let u = unit(c);
    fill_background(c);
    let s = u * 46 / 100;
    let gap = u * 6 / 100;
    let text_w = (u * 80 / 100).min(c.w - s - gap - u * 10 / 100);
    let x0 = (c.w - s - gap - text_w) / 2;
    let y0 = (c.h - s) / 2;
    match &np.cover {
        Some(img) => draw_image(c, img, x0, y0, s),
        None => {
            fill_rect(c, x0, y0, s, s, MUTED, 50);
            let note = "♪";
            let size = s / 2;
            let w = text_width(&f.regular, size, note);
            draw_text(c, &f.regular, size, x0 + (s - w) / 2, y0 + s * 2 / 3, MUTED, note);
        }
    }
    let x = x0 + s + gap;
    let (small, title, line) = (u * 25 / 1000, u * 6 / 100, u * 4 / 100);
    let mut y = c.h / 2 - title;
    draw_text(c, &f.regular, small, x, y, MUTED, "Now playing on the iMac");
    y += title + title / 3;
    let name = if np.title.is_empty() { "AirPlay" } else { np.title.as_str() };
    draw_text(c, &f.bold, title, x, y, WHITE, &fit_text(&f.bold, title, name, text_w));
    if !np.artist.is_empty() {
        y += line + line / 2;
        draw_text(c, &f.regular, line, x, y, ACCENT, &fit_text(&f.regular, line, &np.artist, text_w));
    }
    if !np.album.is_empty() {
        y += line + line / 3;
        draw_text(c, &f.light, line, x, y, MUTED, &fit_text(&f.light, line, &np.album, text_w));
    }
}

/// A one-line message on the background, e.g. while powering off.
pub fn render_message(c: &mut Canvas, f: &Fonts, msg: &str) {
    let u = unit(c);
    fill_background(c);
    let y = c.h / 2;
    draw_centered(c, &f.bold, u * 6 / 100, y, WHITE, msg);
}

