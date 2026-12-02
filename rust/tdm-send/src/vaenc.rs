// SPDX-License-Identifier: MIT
//! Zero-copy H.264 encoding with VA-API, talking to libva directly.
//!
//! GNOME's frames arrive as DMA-BUFs; each is imported as a VA surface (no
//! copy) and converted to NV12 by the GPU's video processor (BT.709,
//! limited range: what the receiver's shader expects). The NV12 surface is
//! encoded as low-delay H.264: P frames with one reference, constant QP,
//! N slices so the receiver can decode with N threads, and an IDR whenever
//! asked.
//!
//! Conversion (Converter, on the capture thread) and encoding (H264, on the
//! encoder thread) use separate VA contexts on one display and share a pool
//! of NV12 surfaces, so the capture thread is never blocked by an encode.
//!
//! A frame wider than hardware H.264 encoders go (4096 pixels) is encoded as
//! its two halves side by side: the video processor crops each half into a
//! pool of its own, and each half has its own encoder, so both encode at
//! once. The receiver joins them (5120x2880 is two 2560x2880 halves, as
//! the Retina 5K panel itself is two tiles).
//!
//! SPS, PPS and slice headers are written here (h264.rs) and handed to the
//! driver as packed headers: drivers differ in what they write themselves
//! (radeonsi writes none), and the SPS then carries the BT.709 colour
//! description.

use crate::h264;
use crate::va::*;
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::Arc;

pub type Result<T> = std::result::Result<T, String>;

fn check(st: VAStatus, what: &str) -> Result<()> {
    if st == VA_STATUS_SUCCESS as VAStatus {
        Ok(())
    } else {
        let msg = unsafe { CStr::from_ptr(vaErrorStr(st)) }.to_string_lossy();
        Err(format!("{what}: {msg}"))
    }
}

const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

/// NV12 surfaces: one being converted into, one waiting, one being encoded
/// (and kept for idle repeats).
pub const POOL: usize = 3;

/// Hardware H.264 encoders stop at this width.
pub const MAX_ENCODE_WIDTH: u32 = 4096;

/// Side-by-side pictures a frame of this width is encoded as.
pub fn tiles_for(width: u32) -> u32 {
    if width > MAX_ENCODE_WIDTH { 2 } else { 1 }
}

/// An open VA display on one render node.
pub struct Display {
    pub dpy: VADisplay,
    _file: File,
}

// libva serialises calls on a display internally; contexts are used by
// one thread each.
unsafe impl Send for Display {}
unsafe impl Sync for Display {}

unsafe extern "C" fn quiet(_ctx: *mut std::ffi::c_void, _msg: *const std::ffi::c_char) {}

impl Display {
    pub fn open(path: &str) -> Result<Display> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("{path}: {e}"))?;
        unsafe {
            let dpy = vaGetDisplayDRM(file.as_raw_fd());
            if dpy.is_null() {
                return Err(format!("{path}: no VA display"));
            }
            vaSetErrorCallback(dpy, Some(quiet), ptr::null_mut());
            vaSetInfoCallback(dpy, Some(quiet), ptr::null_mut());
            let (mut major, mut minor) = (0, 0);
            if let Err(e) = check(vaInitialize(dpy, &mut major, &mut minor), path) {
                vaTerminate(dpy);
                return Err(e);
            }
            Ok(Display { dpy, _file: file })
        }
    }

    pub fn vendor(&self) -> String {
        unsafe {
            let s = vaQueryVendorString(self.dpy);
            if s.is_null() {
                String::new()
            } else {
                CStr::from_ptr(s).to_string_lossy().into_owned()
            }
        }
    }

    fn entrypoints(&self, profile: VAProfile) -> Vec<VAEntrypoint> {
        unsafe {
            let max = vaMaxNumEntrypoints(self.dpy).max(1) as usize;
            let mut eps = vec![0 as VAEntrypoint; max];
            let mut n = 0;
            if vaQueryConfigEntrypoints(self.dpy, profile, eps.as_mut_ptr(), &mut n)
                != VA_STATUS_SUCCESS as VAStatus
            {
                return vec![];
            }
            eps.truncate(n.max(0) as usize);
            eps
        }
    }

    /// The best H.264 encoding profile and entrypoint, if any.
    pub fn h264_encoder(&self) -> Option<(VAProfile, VAEntrypoint)> {
        for profile in [
            VAProfile_VAProfileH264High,
            VAProfile_VAProfileH264Main,
            VAProfile_VAProfileH264ConstrainedBaseline,
        ] {
            let eps = self.entrypoints(profile);
            for ep in [VAEntrypoint_VAEntrypointEncSlice, VAEntrypoint_VAEntrypointEncSliceLP] {
                if eps.contains(&ep) {
                    return Some((profile, ep));
                }
            }
        }
        None
    }

    pub fn can_convert(&self) -> bool {
        self.entrypoints(VAProfile_VAProfileNone)
            .contains(&VAEntrypoint_VAEntrypointVideoProc)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        unsafe {
            vaTerminate(self.dpy);
        }
    }
}

/// One DMA-BUF plane as PipeWire describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DmaBuf {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
    pub size: u32,
    pub modifier: u64,
    pub alpha: bool,
}

#[derive(Clone, Copy)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub qp: u8,
    pub slices: u32,
    pub cabac: bool,
}

/// Opens a converter and one encoder per side-by-side picture (see
/// tiles_for) on one display.
pub fn open(d: Display, cfg: Config) -> Result<(Converter, Vec<H264>)> {
    let (profile, entrypoint) = d.h264_encoder().ok_or("this GPU's VA-API driver has no H.264 encoder")?;
    if !d.can_convert() {
        return Err("this GPU's VA-API driver has no video processor".into());
    }
    let d = Arc::new(d);
    let tiles = tiles_for(cfg.width);
    let tile = Config { width: cfg.width / tiles, ..cfg };
    let (aw, ah) = (tile.width.div_ceil(16) * 16, tile.height.div_ceil(16) * 16);
    let mut pools = Vec::new();
    for _ in 0..tiles {
        pools.push(Arc::new(Pool { s: unsafe { create_nv12::<POOL>(&d, aw, ah)? }, d: d.clone() }));
    }
    let conv = Converter::new(d.clone(), cfg, pools.clone(), aw, ah)?;
    let encs = pools
        .into_iter()
        .map(|pool| H264::new(d.clone(), tile, profile, entrypoint, pool))
        .collect::<Result<Vec<_>>>()?;
    Ok((conv, encs))
}

unsafe fn create_nv12<const N: usize>(d: &Display, w: u32, h: u32) -> Result<[VASurfaceID; N]> {
    let mut s = [VA_INVALID_SURFACE; N];
    let mut attr: VASurfaceAttrib = std::mem::zeroed();
    attr.type_ = VASurfaceAttribType_VASurfaceAttribPixelFormat;
    attr.flags = VA_SURFACE_ATTRIB_SETTABLE;
    attr.value.type_ = VAGenericValueType_VAGenericValueTypeInteger;
    attr.value.value.i = VA_FOURCC_NV12 as i32;
    check(
        vaCreateSurfaces(d.dpy, VA_RT_FORMAT_YUV420, w, h, s.as_mut_ptr(), N as u32, &mut attr, 1),
        "NV12 surfaces",
    )?;
    Ok(s)
}

/// The NV12 surfaces, destroyed once neither side uses them.
pub struct Pool {
    d: Arc<Display>,
    s: [VASurfaceID; POOL],
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe {
            vaDestroySurfaces(self.d.dpy, self.s.as_mut_ptr(), POOL as i32);
        }
    }
}

// ------------------------------------------------------------- converter

pub struct Converter {
    d: Arc<Display>,
    /// The whole frame.
    cfg: Config,
    config: VAConfigID,
    ctx: VAContextID,
    /// One pool per side-by-side picture.
    pools: Vec<Arc<Pool>>,
    imported: HashMap<DmaBuf, VASurfaceID>,
}

impl Converter {
    fn new(d: Arc<Display>, cfg: Config, pools: Vec<Arc<Pool>>, aw: u32, ah: u32) -> Result<Converter> {
        let mut targets: Vec<VASurfaceID> = pools.iter().flat_map(|p| p.s).collect();
        let mut c = Converter { d, cfg, config: VA_INVALID_ID, ctx: VA_INVALID_ID, pools, imported: HashMap::new() };
        unsafe {
            check(
                vaCreateConfig(
                    c.d.dpy,
                    VAProfile_VAProfileNone,
                    VAEntrypoint_VAEntrypointVideoProc,
                    ptr::null_mut(),
                    0,
                    &mut c.config,
                ),
                "video processor config",
            )?;
            check(
                vaCreateContext(
                    c.d.dpy,
                    c.config,
                    aw as i32,
                    ah as i32,
                    VA_PROGRESSIVE as i32,
                    targets.as_mut_ptr(),
                    targets.len() as i32,
                    &mut c.ctx,
                ),
                "video processor context",
            )?;
        }
        Ok(c)
    }

    /// Forgets imported buffers (PipeWire renegotiated or removed them).
    pub fn forget_imports(&mut self) {
        for (_, mut s) in self.imported.drain() {
            unsafe {
                vaDestroySurfaces(self.d.dpy, &mut s, 1);
            }
        }
    }

    /// A VA surface over a DMA-BUF holding a BGRx/BGRA frame, cached per buffer.
    pub fn import(&mut self, b: DmaBuf) -> Result<VASurfaceID> {
        if let Some(&s) = self.imported.get(&b) {
            return Ok(s);
        }
        unsafe {
            let mut desc: VADRMPRIMESurfaceDescriptor = std::mem::zeroed();
            desc.fourcc = if b.alpha { VA_FOURCC_BGRA } else { VA_FOURCC_BGRX };
            desc.width = self.cfg.width;
            desc.height = self.cfg.height;
            desc.num_objects = 1;
            desc.objects[0].fd = b.fd;
            desc.objects[0].size = b.size + b.offset;
            desc.objects[0].drm_format_modifier = b.modifier;
            desc.num_layers = 1;
            desc.layers[0].drm_format = if b.alpha { DRM_FORMAT_ARGB8888 } else { DRM_FORMAT_XRGB8888 };
            desc.layers[0].num_planes = 1;
            desc.layers[0].object_index[0] = 0;
            desc.layers[0].offset[0] = b.offset;
            desc.layers[0].pitch[0] = b.stride;

            let mut attrs: [VASurfaceAttrib; 2] = std::mem::zeroed();
            attrs[0].type_ = VASurfaceAttribType_VASurfaceAttribMemoryType;
            attrs[0].flags = VA_SURFACE_ATTRIB_SETTABLE;
            attrs[0].value.type_ = VAGenericValueType_VAGenericValueTypeInteger;
            attrs[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 as i32;
            attrs[1].type_ = VASurfaceAttribType_VASurfaceAttribExternalBufferDescriptor;
            attrs[1].flags = VA_SURFACE_ATTRIB_SETTABLE;
            attrs[1].value.type_ = VAGenericValueType_VAGenericValueTypePointer;
            attrs[1].value.value.p = &mut desc as *mut _ as *mut std::ffi::c_void;
            let mut s = VA_INVALID_SURFACE;
            check(
                vaCreateSurfaces(
                    self.d.dpy,
                    VA_RT_FORMAT_RGB32,
                    self.cfg.width,
                    self.cfg.height,
                    &mut s,
                    1,
                    attrs.as_mut_ptr(),
                    2,
                ),
                "DMA-BUF import",
            )?;
            self.imported.insert(b, s);
            Ok(s)
        }
    }

    /// Converts an RGB surface into slot `slot` of every pool (each pool
    /// gets its part of the frame) and waits until the GPU is done, so the
    /// source can go back to GNOME at once.
    pub fn convert(&mut self, src: VASurfaceID, slot: usize) -> Result<()> {
        let n = self.pools.len() as u32;
        let tw = self.cfg.width / n;
        for k in 0..n {
            let region = VARectangle { x: (k * tw) as i16, y: 0, width: tw as u16, height: self.cfg.height as u16 };
            self.convert_part(src, self.pools[k as usize].s[slot], (n > 1).then_some(&region))?;
        }
        Ok(())
    }

    fn convert_part(&self, src: VASurfaceID, dst: VASurfaceID, region: Option<&VARectangle>) -> Result<()> {
        unsafe {
            let dpy = self.d.dpy;
            let mut p: VAProcPipelineParameterBuffer = std::mem::zeroed();
            p.surface = src;
            if let Some(r) = region {
                p.surface_region = r;
            }
            p.surface_color_standard = _VAProcColorStandardType_VAProcColorStandardSRGB;
            p.output_color_standard = _VAProcColorStandardType_VAProcColorStandardBT709;
            p.input_color_properties.color_range = VA_SOURCE_RANGE_FULL as u8;
            p.output_color_properties.color_range = VA_SOURCE_RANGE_REDUCED as u8;
            p.output_background_color = 0xff000000;
            let mut buf = VA_INVALID_ID;
            check(
                vaCreateBuffer(
                    dpy,
                    self.ctx,
                    VABufferType_VAProcPipelineParameterBufferType,
                    std::mem::size_of::<VAProcPipelineParameterBuffer>() as u32,
                    1,
                    &mut p as *mut _ as *mut std::ffi::c_void,
                    &mut buf,
                ),
                "conversion parameters",
            )?;
            let r = (|| {
                check(vaBeginPicture(dpy, self.ctx, dst), "conversion begin")?;
                check(vaRenderPicture(dpy, self.ctx, &mut buf, 1), "conversion")?;
                check(vaEndPicture(dpy, self.ctx), "conversion end")?;
                check(vaSyncSurface(dpy, dst), "conversion sync")
            })();
            vaDestroyBuffer(dpy, buf);
            r
        }
    }

    /// For tests: a BGRx surface filled from memory.
    pub fn upload_bgrx(&mut self, pixels: &[u8]) -> Result<VASurfaceID> {
        unsafe {
            let dpy = self.d.dpy;
            let mut attr: VASurfaceAttrib = std::mem::zeroed();
            attr.type_ = VASurfaceAttribType_VASurfaceAttribPixelFormat;
            attr.flags = VA_SURFACE_ATTRIB_SETTABLE;
            attr.value.type_ = VAGenericValueType_VAGenericValueTypeInteger;
            attr.value.value.i = VA_FOURCC_BGRX as i32;
            let mut s = VA_INVALID_SURFACE;
            check(
                vaCreateSurfaces(dpy, VA_RT_FORMAT_RGB32, self.cfg.width, self.cfg.height, &mut s, 1, &mut attr, 1),
                "BGRx surface",
            )?;
            let mut img: VAImage = std::mem::zeroed();
            check(vaDeriveImage(dpy, s, &mut img), "derive image")?;
            let mut p: *mut std::ffi::c_void = ptr::null_mut();
            check(vaMapBuffer(dpy, img.buf, &mut p), "map image")?;
            let row = self.cfg.width as usize * 4;
            for y in 0..self.cfg.height as usize {
                ptr::copy_nonoverlapping(
                    pixels[y * row..].as_ptr(),
                    (p as *mut u8).add(img.offsets[0] as usize + y * img.pitches[0] as usize),
                    row,
                );
            }
            vaUnmapBuffer(dpy, img.buf);
            vaDestroyImage(dpy, img.image_id);
            Ok(s)
        }
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        self.forget_imports();
        unsafe {
            vaDestroyContext(self.d.dpy, self.ctx);
            vaDestroyConfig(self.d.dpy, self.config);
        }
    }
}

// --------------------------------------------------------------- encoder

const LOG2_MAX_FRAME_NUM: u32 = 8;

pub struct H264 {
    d: Arc<Display>,
    cfg: Config,
    mb_w: u32,
    mb_h: u32,
    profile: VAProfile,
    config: VAConfigID,
    ctx: VAContextID,
    pool: Arc<Pool>,
    recon: [VASurfaceID; 2],
    cur_recon: usize,
    coded: VABufferID,
    frame_num: u32,
    idr_id: u16,
    have_ref: bool,
    hdr: h264::Params,
    packed: u32, // VA_ENC_PACKED_HEADER_* the driver accepts
}

impl H264 {
    fn new(
        d: Arc<Display>,
        cfg: Config,
        profile: VAProfile,
        entrypoint: VAEntrypoint,
        pool: Arc<Pool>,
    ) -> Result<H264> {
        let mb_w = cfg.width.div_ceil(16);
        let mb_h = cfg.height.div_ceil(16);
        let (aw, ah) = (mb_w * 16, mb_h * 16);
        let hdr = h264::Params {
            profile: if profile == VAProfile_VAProfileH264High {
                h264::Profile::High
            } else if profile == VAProfile_VAProfileH264Main {
                h264::Profile::Main
            } else {
                h264::Profile::ConstrainedBaseline
            },
            level_idc: 52, // 3840x2160 at 60 fps needs level 5.2
            mb_w,
            mb_h,
            crop_right: aw - cfg.width,
            crop_bottom: ah - cfg.height,
            fps: cfg.fps,
            qp: cfg.qp,
            cabac: cfg.cabac && profile != VAProfile_VAProfileH264ConstrainedBaseline,
            log2_max_frame_num: LOG2_MAX_FRAME_NUM,
        };
        let mut e = H264 {
            recon: unsafe { create_nv12::<2>(&d, aw, ah)? },
            d,
            cfg,
            mb_w,
            mb_h,
            profile,
            config: VA_INVALID_ID,
            ctx: VA_INVALID_ID,
            pool,
            cur_recon: 0,
            coded: VA_INVALID_ID,
            frame_num: 0,
            idr_id: 0,
            have_ref: false,
            hdr,
            packed: 0,
        };
        unsafe {
            let dpy = e.d.dpy;
            let mut q = VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribEncPackedHeaders, value: 0 };
            vaGetConfigAttributes(dpy, profile, entrypoint, &mut q, 1);
            let want = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE;
            e.packed = if q.value == VA_ATTRIB_NOT_SUPPORTED { 0 } else { q.value & want };
            let mut attrs = [
                VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRTFormat, value: VA_RT_FORMAT_YUV420 },
                VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRateControl, value: VA_RC_CQP },
                VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribEncPackedHeaders, value: e.packed },
            ];
            let n = if e.packed != 0 { 3 } else { 2 };
            check(vaCreateConfig(dpy, profile, entrypoint, attrs.as_mut_ptr(), n, &mut e.config), "encoder config")?;
            let mut targets: Vec<VASurfaceID> = e.recon.iter().chain(e.pool.s.iter()).copied().collect();
            check(
                vaCreateContext(
                    dpy,
                    e.config,
                    aw as i32,
                    ah as i32,
                    VA_PROGRESSIVE as i32,
                    targets.as_mut_ptr(),
                    targets.len() as i32,
                    &mut e.ctx,
                ),
                "encoder context",
            )?;
            check(
                vaCreateBuffer(dpy, e.ctx, VABufferType_VAEncCodedBufferType, aw * ah * 3 / 2, 1, ptr::null_mut(), &mut e.coded),
                "coded buffer",
            )?;
        }
        Ok(e)
    }

    /// Encodes pool slot `slot`; returns one Annex B access unit.
    pub fn encode(&mut self, slot: usize, force_idr: bool) -> Result<Vec<u8>> {
        let idr = force_idr || !self.have_ref;
        if idr {
            self.frame_num = 0;
            self.idr_id = self.idr_id.wrapping_add(1);
        }
        let input = self.pool.s[slot];
        let recon = self.recon[self.cur_recon];
        let reference = self.recon[1 - self.cur_recon];
        let poc = (2 * self.frame_num) as i32;
        let mut buffers = Vec::new();
        let r = unsafe { self.submit(input, recon, reference, idr, poc, &mut buffers) };
        unsafe {
            for b in buffers {
                vaDestroyBuffer(self.d.dpy, b);
            }
        }
        r?;
        let out = unsafe { self.read_coded()? };
        self.have_ref = true;
        self.cur_recon = 1 - self.cur_recon;
        self.frame_num = (self.frame_num + 1) % (1 << LOG2_MAX_FRAME_NUM);
        Ok(out)
    }

    unsafe fn param<T>(&self, ty: VABufferType, v: &mut T, out: &mut Vec<VABufferID>) -> Result<()> {
        let mut id = VA_INVALID_ID;
        check(
            vaCreateBuffer(
                self.d.dpy,
                self.ctx,
                ty,
                std::mem::size_of::<T>() as u32,
                1,
                v as *mut T as *mut std::ffi::c_void,
                &mut id,
            ),
            "encoder parameters",
        )?;
        out.push(id);
        Ok(())
    }

    unsafe fn packed_header(&self, ty: u32, data: &[u8], bits: usize, out: &mut Vec<VABufferID>) -> Result<()> {
        let mut p: VAEncPackedHeaderParameterBuffer = std::mem::zeroed();
        p.type_ = ty;
        p.bit_length = bits as u32;
        p.has_emulation_bytes = 1;
        self.param(VABufferType_VAEncPackedHeaderParameterBufferType, &mut p, out)?;
        let mut id = VA_INVALID_ID;
        check(
            vaCreateBuffer(
                self.d.dpy,
                self.ctx,
                VABufferType_VAEncPackedHeaderDataBufferType,
                data.len() as u32,
                1,
                data.as_ptr() as *mut std::ffi::c_void,
                &mut id,
            ),
            "packed header",
        )?;
        out.push(id);
        Ok(())
    }

    unsafe fn submit(
        &mut self,
        input: VASurfaceID,
        recon: VASurfaceID,
        reference: VASurfaceID,
        idr: bool,
        poc: i32,
        buffers: &mut Vec<VABufferID>,
    ) -> Result<()> {
        let invalid = || {
            let mut p: VAPictureH264 = std::mem::zeroed();
            p.picture_id = VA_INVALID_SURFACE;
            p.flags = VA_PICTURE_H264_INVALID;
            p
        };
        let ref_pic = || {
            let mut p: VAPictureH264 = std::mem::zeroed();
            p.picture_id = reference;
            p.frame_idx = (self.frame_num + (1 << LOG2_MAX_FRAME_NUM) - 1) % (1 << LOG2_MAX_FRAME_NUM);
            p.flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE;
            p.TopFieldOrderCnt = poc - 2;
            p.BottomFieldOrderCnt = poc - 2;
            p
        };

        if idr {
            let mut seq: VAEncSequenceParameterBufferH264 = std::mem::zeroed();
            seq.seq_parameter_set_id = 0;
            seq.level_idc = self.hdr.level_idc;
            seq.ip_period = 1;
            seq.max_num_ref_frames = 1;
            seq.picture_width_in_mbs = self.mb_w as u16;
            seq.picture_height_in_mbs = self.mb_h as u16;
            let f = &mut seq.seq_fields.bits;
            f.set_chroma_format_idc(1);
            f.set_frame_mbs_only_flag(1);
            f.set_direct_8x8_inference_flag(1);
            f.set_log2_max_frame_num_minus4(LOG2_MAX_FRAME_NUM - 4);
            f.set_pic_order_cnt_type(2);
            f.set_log2_max_pic_order_cnt_lsb_minus4(4);
            if self.hdr.crop_right != 0 || self.hdr.crop_bottom != 0 {
                seq.frame_cropping_flag = 1;
                seq.frame_crop_right_offset = self.hdr.crop_right / 2;
                seq.frame_crop_bottom_offset = self.hdr.crop_bottom / 2;
            }
            seq.vui_parameters_present_flag = 1;
            seq.vui_fields.bits.set_timing_info_present_flag(1);
            seq.vui_fields.bits.set_bitstream_restriction_flag(1);
            seq.vui_fields.bits.set_log2_max_mv_length_horizontal(15);
            seq.vui_fields.bits.set_log2_max_mv_length_vertical(15);
            seq.num_units_in_tick = 1;
            seq.time_scale = 2 * self.cfg.fps;
            self.param(VABufferType_VAEncSequenceParameterBufferType, &mut seq, buffers)?;
        }

        let mut pic: VAEncPictureParameterBufferH264 = std::mem::zeroed();
        pic.CurrPic.picture_id = recon;
        pic.CurrPic.frame_idx = self.frame_num;
        pic.CurrPic.TopFieldOrderCnt = poc;
        pic.CurrPic.BottomFieldOrderCnt = poc;
        for r in pic.ReferenceFrames.iter_mut() {
            *r = invalid();
        }
        if !idr {
            pic.ReferenceFrames[0] = ref_pic();
        }
        pic.coded_buf = self.coded;
        pic.frame_num = self.frame_num as u16;
        pic.pic_init_qp = self.cfg.qp;
        let pf = &mut pic.pic_fields.bits;
        pf.set_idr_pic_flag(idr as u32);
        pf.set_reference_pic_flag(1);
        pf.set_entropy_coding_mode_flag(self.hdr.cabac as u32);
        pf.set_transform_8x8_mode_flag((self.profile == VAProfile_VAProfileH264High) as u32);
        pf.set_deblocking_filter_control_present_flag(1);
        self.param(VABufferType_VAEncPictureParameterBufferType, &mut pic, buffers)?;

        if idr && self.packed & VA_ENC_PACKED_HEADER_SEQUENCE != 0 {
            let sps = h264::sps(&self.hdr);
            self.packed_header(VAEncPackedHeaderType_VAEncPackedHeaderSequence, &sps, sps.len() * 8, buffers)?;
        }
        if idr && self.packed & VA_ENC_PACKED_HEADER_PICTURE != 0 {
            let pps = h264::pps(&self.hdr);
            self.packed_header(VAEncPackedHeaderType_VAEncPackedHeaderPicture, &pps, pps.len() * 8, buffers)?;
        }

        let slices = self.cfg.slices.clamp(1, self.mb_h);
        for i in 0..slices {
            // Whole macroblock rows per slice, spread evenly.
            let first_row = self.mb_h * i / slices;
            let end_row = self.mb_h * (i + 1) / slices;
            let mut s: VAEncSliceParameterBufferH264 = std::mem::zeroed();
            s.macroblock_address = first_row * self.mb_w;
            s.num_macroblocks = (end_row - first_row) * self.mb_w;
            s.macroblock_info = VA_INVALID_ID;
            s.slice_type = if idr { 2 } else { 0 }; // I or P
            s.idr_pic_id = self.idr_id;
            s.pic_order_cnt_lsb = (poc & 0xff) as u16;
            for r in s.RefPicList0.iter_mut().chain(s.RefPicList1.iter_mut()) {
                *r = invalid();
            }
            if !idr {
                s.RefPicList0[0] = ref_pic();
            }
            s.direct_spatial_mv_pred_flag = 1;
            if self.packed & VA_ENC_PACKED_HEADER_SLICE != 0 {
                let (hdr, bits) = h264::slice_header(&self.hdr, s.macroblock_address, idr, self.frame_num, self.idr_id);
                self.packed_header(VAEncPackedHeaderType_VAEncPackedHeaderSlice, &hdr, bits, buffers)?;
            }
            self.param(VABufferType_VAEncSliceParameterBufferType, &mut s, buffers)?;
        }

        let dpy = self.d.dpy;
        check(vaBeginPicture(dpy, self.ctx, input), "encode begin")?;
        let r = check(vaRenderPicture(dpy, self.ctx, buffers.as_mut_ptr(), buffers.len() as i32), "encode");
        check(vaEndPicture(dpy, self.ctx), "encode end")?;
        r
    }

    unsafe fn read_coded(&mut self) -> Result<Vec<u8>> {
        let dpy = self.d.dpy;
        let mut p: *mut std::ffi::c_void = ptr::null_mut();
        check(vaMapBuffer(dpy, self.coded, &mut p), "coded buffer")?;
        let mut out = Vec::new();
        let mut seg = p as *const VACodedBufferSegment;
        while !seg.is_null() {
            let s = &*seg;
            out.extend_from_slice(std::slice::from_raw_parts(s.buf as *const u8, s.size as usize));
            seg = s.next as *const VACodedBufferSegment;
        }
        vaUnmapBuffer(dpy, self.coded);
        Ok(out)
    }
}

impl Drop for H264 {
    fn drop(&mut self) {
        unsafe {
            vaDestroyBuffer(self.d.dpy, self.coded);
            vaDestroyContext(self.d.dpy, self.ctx);
            vaDestroyConfig(self.d.dpy, self.config);
            vaDestroySurfaces(self.d.dpy, self.recon.as_mut_ptr(), 2);
        }
    }
}
