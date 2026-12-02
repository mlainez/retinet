// SPDX-License-Identifier: MIT
//! The idle screen on the GPU (tdm-rx --idle): the stick's background
//! pictures, each drifting slowly (a few percent of zoom and pan over the
//! time it is shown) and crossfading into the next, under a layer of text
//! that tdm draws (the slate, "Now playing") and writes to a file.
//!
//! Environment (set by tdm): TDM_IDLE_OVERLAY, the text layer (u32 width,
//! u32 height, little-endian, then premultiplied BGRA rows); TDM_BACKGROUNDS,
//! the folder of JPEGs; TDM_BACKGROUND_SECS, how long each is shown.

use crate::display::Display;
use glow::HasContext;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

/// Crossfade between two pictures.
const FADE: Duration = Duration::from_secs(3);
/// Zoom over a picture's time on screen: from 1 to this, or back.
const DRIFT_ZOOM: f32 = 1.08;
const FRAME: Duration = Duration::from_millis(33);
const OVERLAY_CHECK: Duration = Duration::from_millis(250);

const VS: &str = "#version 300 es
uniform vec2 scale;
uniform vec2 offset;
out vec2 uv;
out float sy;
void main() {
  vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
  vec2 s = vec2(p.x, 1.0 - p.y);
  uv = offset + s * scale;
  sy = s.y;
  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}";

// Premultiplied output: pictures darkened (about 40 %, a little more at
// the top and bottom) so the text stays readable; the text layer as is.
const FS: &str = "#version 300 es
precision mediump float;
in vec2 uv;
in float sy;
uniform sampler2D tex;
uniform float alpha;
uniform float shade;
uniform bool bgra;
out vec4 color;
void main() {
  vec4 t = texture(tex, uv);
  if (bgra) t = t.bgra;
  if (shade > 0.0) {
    float d = 2.0 * sy - 1.0;
    color = vec4(t.rgb * (shade - 0.12 * d * d) * alpha, alpha);
  } else {
    color = t * alpha;
  }
}";

/// A small random number generator (xorshift), seeded from the clock.
struct Rng(u64);

impl Rng {
    fn new() -> Rng {
        let seed = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
        Rng(seed | 1)
    }
    /// In [0, 1).
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
}

/// A picture on the GPU and how it drifts.
struct Picture {
    tex: glow::Texture,
    w: f32,
    h: f32,
    shown: Instant,
    zoom: (f32, f32),
    centre: ((f32, f32), (f32, f32)),
}

impl Picture {
    fn new(tex: glow::Texture, w: u32, h: u32, rng: &mut Rng) -> Picture {
        let zoom = if rng.next() < 0.5 { (1.0, DRIFT_ZOOM) } else { (DRIFT_ZOOM, 1.0) };
        let mut c = || 0.4 + 0.2 * rng.next();
        let centre = ((c(), c()), (c(), c()));
        Picture { tex, w: w as f32, h: h as f32, shown: Instant::now(), zoom, centre }
    }

    /// The part of the picture on screen: (scale, offset) of its texture
    /// coordinates, for a screen of aspect `aspect`, at `t` in [0, 1] of its
    /// time on screen.
    fn view(&self, aspect: f32, t: f32) -> ([f32; 2], [f32; 2]) {
        // Cover the screen, cropping the picture's longer side.
        let pa = self.w / self.h;
        let (fx, fy) = if pa > aspect { (aspect / pa, 1.0) } else { (1.0, pa / aspect) };
        let z = self.zoom.0 + (self.zoom.1 - self.zoom.0) * t;
        let (sx, sy) = (fx / z, fy / z);
        let lerp = |a: f32, b: f32| a + (b - a) * t;
        let cx = lerp(self.centre.0 .0, self.centre.1 .0).clamp(sx / 2.0, 1.0 - sx / 2.0);
        let cy = lerp(self.centre.0 .1, self.centre.1 .1).clamp(sy / 2.0, 1.0 - sy / 2.0);
        ([sx, sy], [cx - sx / 2.0, cy - sy / 2.0])
    }
}

struct Gl {
    prog: glow::Program,
    scale: Option<glow::UniformLocation>,
    offset: Option<glow::UniformLocation>,
    alpha: Option<glow::UniformLocation>,
    shade: Option<glow::UniformLocation>,
    bgra: Option<glow::UniformLocation>,
}

unsafe fn setup(gl: &glow::Context) -> Result<Gl, String> {
    let compile = |kind, src: &str| -> Result<glow::Shader, String> {
        let s = gl.create_shader(kind)?;
        gl.shader_source(s, src);
        gl.compile_shader(s);
        if !gl.get_shader_compile_status(s) {
            return Err(format!("idle shader: {}", gl.get_shader_info_log(s)));
        }
        Ok(s)
    };
    let prog = gl.create_program()?;
    gl.attach_shader(prog, compile(glow::VERTEX_SHADER, VS)?);
    gl.attach_shader(prog, compile(glow::FRAGMENT_SHADER, FS)?);
    gl.link_program(prog);
    if !gl.get_program_link_status(prog) {
        return Err(format!("idle shader link: {}", gl.get_program_info_log(prog)));
    }
    gl.use_program(Some(prog));
    gl.uniform_1_i32(gl.get_uniform_location(prog, "tex").as_ref(), 0);
    gl.enable(glow::BLEND);
    gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
    gl.clear_color(0.0, 0.0, 0.0, 1.0);
    let u = |n: &str| gl.get_uniform_location(prog, n);
    Ok(Gl { prog, scale: u("scale"), offset: u("offset"), alpha: u("alpha"), shade: u("shade"), bgra: u("bgra") })
}

unsafe fn upload(gl: &glow::Context, w: u32, h: u32, rgba: &[u8]) -> Result<glow::Texture, String> {
    let t = gl.create_texture()?;
    gl.active_texture(glow::TEXTURE0);
    gl.bind_texture(glow::TEXTURE_2D, Some(t));
    for (p, v) in [
        (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
        (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
        (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
        (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
    ] {
        gl.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
    }
    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RGBA8 as i32,
        w as i32,
        h as i32,
        0,
        glow::RGBA,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(Some(rgba)),
    );
    Ok(t)
}

/// A JPEG as RGBA.
fn decode(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let data = std::fs::read(path).ok()?;
    let mut d = zune_jpeg::JpegDecoder::new(&data);
    let px = d.decode().ok()?;
    let info = d.info()?;
    let n = d.get_output_colorspace()?.num_components();
    let (w, h) = (info.width as u32, info.height as u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for p in px.chunks_exact(n).take((w * h) as usize) {
        let (r, g, b) = if n >= 3 { (p[0], p[1], p[2]) } else { (p[0], p[0], p[0]) };
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    Some((w, h, rgba))
}

fn pictures(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
        })
        .collect();
    v.sort();
    v
}

/// The text layer file: (width, height, premultiplied BGRA).
fn read_overlay(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let data = std::fs::read(path).ok()?;
    let w = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
    let h = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?);
    let px = data.get(8..8 + (w * h * 4) as usize)?.to_vec();
    Some((w, h, px))
}

pub fn run(disp: &mut Display, quit: &AtomicBool) -> Result<(), String> {
    let overlay_path = PathBuf::from(std::env::var("TDM_IDLE_OVERLAY").unwrap_or_else(|_| "/run/tdm-idle/overlay".into()));
    let dir = PathBuf::from(std::env::var("TDM_BACKGROUNDS").unwrap_or_else(|_| "/run/retinet-stick/backgrounds".into()));
    let secs: u64 = std::env::var("TDM_BACKGROUND_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(300);
    // 0: one picture, kept.
    let every = if secs == 0 { Duration::from_secs(u32::MAX as u64) } else { Duration::from_secs(secs.max(10)) };

    let (w, h) = disp.mode_size();
    let aspect = w as f32 / h as f32;
    let gl = unsafe { setup(disp.gl())? };
    let mut rng = Rng::new();

    // Pictures are decoded on a thread of their own: the drift never stops
    // for one.
    let (want_tx, want_rx) = mpsc::channel::<PathBuf>();
    let (got_tx, got_rx) = mpsc::channel::<Option<(u32, u32, Vec<u8>)>>();
    std::thread::spawn(move || {
        while let Ok(p) = want_rx.recv() {
            if got_tx.send(decode(&p)).is_err() {
                return;
            }
        }
    });
    let mut next_index = (rng.next() * 1000.0) as usize;
    let mut loading = false;
    let ask = |loading: &mut bool, rng_index: &mut usize| {
        let files = pictures(&dir);
        if files.is_empty() {
            return;
        }
        let f = files[*rng_index % files.len()].clone();
        *rng_index += 1;
        if want_tx.send(f).is_ok() {
            *loading = true;
        }
    };
    ask(&mut loading, &mut next_index);

    let mut current: Option<Picture> = None;
    let mut incoming: Option<(Picture, Instant)> = None;
    let mut overlay: Option<glow::Texture> = None;
    let mut overlay_seen: Option<SystemTime> = None;
    let mut overlay_checked = Instant::now() - OVERLAY_CHECK;
    let span = every + FADE;

    while !quit.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        unsafe {
            let g = disp.gl();
            // A picture decoded: the first one shows at once, later ones fade in.
            if let Ok(got) = got_rx.try_recv() {
                loading = false;
                if let Some((pw, ph, rgba)) = got {
                    let tex = upload(g, pw, ph, &rgba)?;
                    let p = Picture::new(tex, pw, ph, &mut rng);
                    if current.is_none() {
                        current = Some(p);
                    } else {
                        incoming = Some((p, Instant::now()));
                    }
                }
            }
            if let Some((p, since)) = incoming.take() {
                if since.elapsed() >= FADE {
                    if let Some(old) = current.replace(p) {
                        g.delete_texture(old.tex);
                    }
                } else {
                    incoming = Some((p, since));
                }
            }
            if incoming.is_none() && !loading && current.as_ref().is_none_or(|c| c.shown.elapsed() >= every) {
                ask(&mut loading, &mut next_index);
            }
            // The text layer, when tdm writes a new one.
            if overlay_checked.elapsed() >= OVERLAY_CHECK {
                overlay_checked = Instant::now();
                let m = std::fs::metadata(&overlay_path).and_then(|m| m.modified()).ok();
                if m.is_some() && m != overlay_seen {
                    if let Some((ow, oh, px)) = read_overlay(&overlay_path) {
                        if let Some(old) = overlay.take() {
                            g.delete_texture(old);
                        }
                        overlay = Some(upload(g, ow, oh, &px)?);
                        overlay_seen = m;
                    }
                }
            }

            g.viewport(0, 0, w as i32, h as i32);
            g.clear(glow::COLOR_BUFFER_BIT);
            g.use_program(Some(gl.prog));
            g.active_texture(glow::TEXTURE0);
            let draw = |p: &Picture, alpha: f32| {
                let t = (p.shown.elapsed().as_secs_f32() / span.as_secs_f32()).clamp(0.0, 1.0);
                let (scale, offset) = p.view(aspect, t);
                g.bind_texture(glow::TEXTURE_2D, Some(p.tex));
                g.uniform_2_f32(gl.scale.as_ref(), scale[0], scale[1]);
                g.uniform_2_f32(gl.offset.as_ref(), offset[0], offset[1]);
                g.uniform_1_f32(gl.alpha.as_ref(), alpha);
                g.uniform_1_f32(gl.shade.as_ref(), 0.4);
                g.uniform_1_i32(gl.bgra.as_ref(), 0);
                g.draw_arrays(glow::TRIANGLES, 0, 3);
            };
            if let Some(p) = &current {
                draw(p, 1.0);
            }
            if let Some((p, since)) = &incoming {
                // Smoothstep: the fade starts and ends gently.
                let x = (since.elapsed().as_secs_f32() / FADE.as_secs_f32()).clamp(0.0, 1.0);
                draw(p, x * x * (3.0 - 2.0 * x));
            }
            if let Some(t) = overlay {
                g.bind_texture(glow::TEXTURE_2D, Some(t));
                g.uniform_2_f32(gl.scale.as_ref(), 1.0, 1.0);
                g.uniform_2_f32(gl.offset.as_ref(), 0.0, 0.0);
                g.uniform_1_f32(gl.alpha.as_ref(), 1.0);
                g.uniform_1_f32(gl.shade.as_ref(), 0.0);
                g.uniform_1_i32(gl.bgra.as_ref(), 1);
                g.draw_arrays(glow::TRIANGLES, 0, 3);
            }
        }
        disp.present(quit)?;
        if let Some(rest) = FRAME.checked_sub(t0.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_stays_inside_the_picture() {
        let mut rng = Rng(12345);
        for _ in 0..200 {
            let p = Picture::new(glow::NativeTexture(std::num::NonZeroU32::new(1).unwrap()), 8256, 5504, &mut rng);
            for t in [0.0, 0.3, 1.0] {
                let ([sx, sy], [ox, oy]) = p.view(16.0 / 9.0, t);
                assert!(ox >= -1e-6 && oy >= -1e-6 && ox + sx <= 1.0 + 1e-6 && oy + sy <= 1.0 + 1e-6);
                // Screen aspect kept: the shown part is 16:9 in pixels.
                assert!(((sx * 8256.0) / (sy * 5504.0) - 16.0 / 9.0).abs() < 1e-3);
            }
        }
    }
}
