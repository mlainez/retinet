//! The panel: KMS mode setting, GBM/EGL/GLES3 rendering, page flips.
//!
//! Decoded YUV planes are uploaded as textures and converted to RGB by a
//! shader (BT.709 limited range), scaled to the panel's mode by the GPU.
//! A flip normally waits for vblank; with async flips (if the driver allows
//! them) it happens at once, up to one refresh sooner, possibly tearing.

use crate::av::*;
use crate::decode::Picture;
use drm::control::{connector, crtc, framebuffer, Device as ControlDevice, Mode, PageFlipFlags};
use drm::Device as DrmDevice;
use gbm::AsRaw;
use glow::HasContext;
use khronos_egl as egl;
use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Card(pub std::fs::File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl DrmDevice for Card {}
impl ControlDevice for Card {}

/// The first DRM card with connectors (the GPU driving the panel).
pub fn open_card() -> Result<Card, String> {
    for i in 0..8 {
        let path = format!("/dev/dri/card{i}");
        let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else { continue };
        let card = Card(f);
        if card.resource_handles().is_ok_and(|r| !r.connectors().is_empty()) {
            return Ok(card);
        }
    }
    Err("no DRM card with connectors".into())
}

pub struct Output {
    pub conn: connector::Handle,
    pub crtc: crtc::Handle,
    pub mode: Mode,
}

/// The connected connector, its preferred mode and a CRTC for it.
pub fn pick_output(card: &Card) -> Result<Output, String> {
    let res = card.resource_handles().map_err(|e| e.to_string())?;
    for &c in res.connectors() {
        let Ok(info) = card.get_connector(c, false) else { continue };
        if info.state() != connector::State::Connected || info.modes().is_empty() {
            continue;
        }
        let mode = info
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(drm::control::ModeTypeFlags::PREFERRED))
            .copied()
            .unwrap_or(info.modes()[0]);
        for &e in info.encoders() {
            let Ok(enc) = card.get_encoder(e) else { continue };
            if let Some(&crtc) = res.filter_crtcs(enc.possible_crtcs()).first() {
                return Ok(Output { conn: c, crtc, mode });
            }
        }
    }
    Err("no connected display".into())
}

const VS: &str = "#version 300 es
out vec2 uv;
void main() {
  vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
  uv = vec2(p.x, 1.0 - p.y);
  gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}";

// BT.709 limited range YCbCr to RGB.
const FS: &str = "#version 300 es
precision mediump float;
in vec2 uv;
uniform sampler2D ty, tu, tv;
out vec4 color;
void main() {
  float y = (texture(ty, uv).r - 0.0625) * 1.1644;
  float u = texture(tu, uv).r - 0.5;
  float v = texture(tv, uv).r - 0.5;
  color = vec4(y + 1.7927 * v, y - 0.2132 * u - 0.5329 * v, y + 2.1124 * u, 1.0);
}";

const DRM_FORMAT_XRGB8888: i32 = i32::from_le_bytes(*b"XR24");
const EGL_PLATFORM_GBM_KHR: egl::Enum = 0x31D7;

pub struct Display {
    card: Arc<Card>,
    out: Output,
    surface: gbm::Surface<()>,
    _gbm: gbm::Device<std::fs::File>,
    egl: egl::Instance<egl::Static>,
    dpy: egl::Display,
    egl_surface: egl::Surface,
    gl: glow::Context,
    tex: [glow::Texture; 3],
    tex_size: [(i32, i32); 3],
    fbs: HashMap<u32, framebuffer::Handle>,
    shown: Option<gbm::BufferObject<()>>,
    pub mode_set: Arc<AtomicBool>,
    async_flip: bool,
}

impl Display {
    pub fn new(card: Arc<Card>, out: Output, want_async: bool) -> Result<Display, String> {
        let (w, h) = out.mode.size();
        let gbm = gbm::Device::new(card.0.try_clone().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let surface = gbm
            .create_surface::<()>(
                w as u32,
                h as u32,
                gbm::Format::Xrgb8888,
                gbm::BufferObjectFlags::SCANOUT | gbm::BufferObjectFlags::RENDERING,
            )
            .map_err(|e| e.to_string())?;
        let egl = egl::Instance::new(egl::Static);
        let e = |e: egl::Error| e.to_string();
        let dpy = unsafe {
            egl.get_platform_display(EGL_PLATFORM_GBM_KHR, gbm.as_raw() as *mut std::ffi::c_void, &[egl::ATTRIB_NONE])
        }
        .map_err(e)?;
        egl.initialize(dpy).map_err(e)?;
        egl.bind_api(egl::OPENGL_ES_API).map_err(e)?;
        let attrs = [
            egl::SURFACE_TYPE,
            egl::WINDOW_BIT,
            egl::RED_SIZE,
            8,
            egl::GREEN_SIZE,
            8,
            egl::BLUE_SIZE,
            8,
            egl::ALPHA_SIZE,
            0,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::NONE,
        ];
        let mut configs = Vec::with_capacity(64);
        egl.choose_config(dpy, &attrs, &mut configs).map_err(e)?;
        let config = configs
            .into_iter()
            .find(|c| egl.get_config_attrib(dpy, *c, egl::NATIVE_VISUAL_ID).ok() == Some(DRM_FORMAT_XRGB8888))
            .ok_or("no EGL config for XRGB8888")?;
        let ctx = egl.create_context(dpy, config, None, &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE]).map_err(e)?;
        let egl_surface =
            unsafe { egl.create_window_surface(dpy, config, surface.as_raw() as egl::NativeWindowType, None) }
                .map_err(e)?;
        egl.make_current(dpy, Some(egl_surface), Some(egl_surface), Some(ctx)).map_err(e)?;
        let _ = egl.swap_interval(dpy, 0);
        let gl = unsafe {
            glow::Context::from_loader_function(|s| {
                egl.get_proc_address(s).map_or(std::ptr::null(), |p| p as *const std::ffi::c_void)
            })
        };
        let tex = unsafe { setup_gl(&gl)? };
        let async_flip =
            want_async && card.get_driver_capability(drm::DriverCapability::ASyncPageFlip).is_ok_and(|v| v != 0);
        if want_async {
            eprintln!("tdm-rx: immediate flips {}", if async_flip { "on" } else { "not supported by the driver" });
        }
        eprintln!("tdm-rx: {}x{}@{} on connector {:?}", w, h, out.mode.vrefresh(), out.conn);
        Ok(Display {
            card,
            out,
            surface,
            _gbm: gbm,
            egl,
            dpy,
            egl_surface,
            gl,
            tex,
            tex_size: [(0, 0); 3],
            fbs: HashMap::new(),
            shown: None,
            mode_set: Arc::new(AtomicBool::new(false)),
            async_flip,
        })
    }

    pub fn mode_size(&self) -> (u16, u16) {
        self.out.mode.size()
    }

    pub fn crtc(&self) -> crtc::Handle {
        self.out.crtc
    }

    /// Uploads the planes and draws them scaled to the panel.
    pub fn draw(&mut self, pic: &Picture) {
        let f = pic.frame();
        let (sx, sy) = match f.format {
            x if x == AVPixelFormat_AV_PIX_FMT_YUV444P || x == AVPixelFormat_AV_PIX_FMT_YUVJ444P => (0, 0),
            _ => (1, 1),
        };
        let gl = &self.gl;
        unsafe {
            for i in 0..3 {
                let (pw, ph) = if i == 0 { (f.width, f.height) } else { ((f.width + sx) >> sx, (f.height + sy) >> sy) };
                let stride = f.linesize[i];
                let data = std::slice::from_raw_parts(f.data[i], (stride * ph) as usize);
                gl.active_texture(glow::TEXTURE0 + i as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.tex[i]));
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, stride);
                if self.tex_size[i] != (pw, ph) {
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::R8 as i32,
                        pw,
                        ph,
                        0,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(data)),
                    );
                    self.tex_size[i] = (pw, ph);
                } else {
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        0,
                        pw,
                        ph,
                        glow::RED,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(data)),
                    );
                }
            }
            let (w, h) = self.out.mode.size();
            gl.viewport(0, 0, w as i32, h as i32);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }

    /// Shows what was drawn; returns when it is on screen.
    pub fn present(&mut self, quit: &AtomicBool) -> Result<(), String> {
        self.egl.swap_buffers(self.dpy, self.egl_surface).map_err(|e| e.to_string())?;
        let bo = unsafe { self.surface.lock_front_buffer() }.map_err(|e| e.to_string())?;
        let handle = unsafe { bo.handle().u32_ };
        let fb = match self.fbs.get(&handle) {
            Some(&fb) => fb,
            None => {
                let fb = self.card.add_framebuffer(&bo, 24, 32).map_err(|e| format!("framebuffer: {e}"))?;
                self.fbs.insert(handle, fb);
                fb
            }
        };
        if !self.mode_set.load(Ordering::Acquire) {
            self.card
                .set_crtc(self.out.crtc, Some(fb), (0, 0), &[self.out.conn], Some(self.out.mode))
                .map_err(|e| format!("set mode: {e}"))?;
            self.mode_set.store(true, Ordering::Release);
        } else {
            let mut flags = PageFlipFlags::EVENT;
            if self.async_flip {
                flags |= PageFlipFlags::ASYNC;
            }
            let r = self.card.page_flip(self.out.crtc, fb, flags, None);
            if r.is_err() && self.async_flip {
                // Some planes or modes refuse async flips; fall back.
                self.async_flip = false;
                self.card.page_flip(self.out.crtc, fb, PageFlipFlags::EVENT, None).map_err(|e| format!("flip: {e}"))?;
            } else {
                r.map_err(|e| format!("flip: {e}"))?;
            }
            self.wait_flip(quit);
        }
        // The previous buffer is off screen now; GBM may reuse it.
        self.shown = Some(bo);
        Ok(())
    }

    fn wait_flip(&self, quit: &AtomicBool) {
        while !quit.load(Ordering::Relaxed) {
            let mut p = libc::pollfd { fd: std::os::fd::AsRawFd::as_raw_fd(&self.card.0), events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut p, 1, 100) } <= 0 {
                continue;
            }
            let Ok(events) = self.card.receive_events() else { return };
            for ev in events {
                if matches!(ev, drm::control::Event::PageFlip(_)) {
                    return;
                }
            }
        }
    }
}

unsafe fn setup_gl(gl: &glow::Context) -> Result<[glow::Texture; 3], String> {
    let compile = |kind, src: &str| -> Result<glow::Shader, String> {
        let s = gl.create_shader(kind)?;
        gl.shader_source(s, src);
        gl.compile_shader(s);
        if !gl.get_shader_compile_status(s) {
            return Err(format!("shader: {}", gl.get_shader_info_log(s)));
        }
        Ok(s)
    };
    let prog = gl.create_program()?;
    gl.attach_shader(prog, compile(glow::VERTEX_SHADER, VS)?);
    gl.attach_shader(prog, compile(glow::FRAGMENT_SHADER, FS)?);
    gl.link_program(prog);
    if !gl.get_program_link_status(prog) {
        return Err(format!("shader link: {}", gl.get_program_info_log(prog)));
    }
    gl.use_program(Some(prog));
    let mut tex = Vec::new();
    for (i, name) in ["ty", "tu", "tv"].iter().enumerate() {
        gl.uniform_1_i32(gl.get_uniform_location(prog, name).as_ref(), i as i32);
        let t = gl.create_texture()?;
        gl.active_texture(glow::TEXTURE0 + i as u32);
        gl.bind_texture(glow::TEXTURE_2D, Some(t));
        for (p, v) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
        }
        tex.push(t);
    }
    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
    let vao = gl.create_vertex_array()?;
    gl.bind_vertex_array(Some(vao));
    Ok([tex[0], tex[1], tex[2]])
}
