// SPDX-License-Identifier: MIT
//! H.264 with VideoToolbox in real time (no frame reordering, CAVLC so the
//! iMac decodes faster, BT.709, low-latency rate control on Apple silicon),
//! straight to RTP: the output
//! callback sends each frame as it comes out of the encoder, with SPS and
//! PPS in front of every keyframe.
//!
//! A frame wider than H.264 encoders go (4096 pixels) is sent as its two
//! halves side by side, each with an encoder and an RTP stream of its own
//! (PORT and PORT+1): ScreenCaptureKit captures each half on its own, and
//! each half is encoded on a thread of its own. Both halves of a frame
//! carry the same timestamp, so the iMac shows them together.

use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_H264, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVImageBuffer,
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress,
};
use objc2_video_toolbox::{
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_H264EntropyMode, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTH264EntropyMode_CAVLC, kVTProfileLevel_H264_High_AutoLevel,
    kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl, VTCompressionSession, VTEncodeInfoFlags,
    VTSessionCopyProperty, VTSessionSetProperty,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use tdm_proto::Rtp;

/// What the output callback needs, shared with it through the session's
/// reference constant.
pub struct Output {
    pub rtp: Mutex<Rtp>,
    pub epoch: Instant,
    /// Frames encoded and sent, their bytes, and the sum of their encoding
    /// times (capture to encoder output) in microseconds.
    pub sent: AtomicU32,
    pub bytes: AtomicU64,
    pub encode_us: AtomicU64,
}

/// VideoToolbox settings that cost or save time on some Macs.
#[derive(Clone, Copy)]
pub struct Tuning {
    /// Low-latency rate control (an encoder specification).
    pub low_latency: bool,
    /// Real-time encoding (kVTCompressionPropertyKey_RealTime).
    pub real_time: bool,
    /// Encoding speed over quality.
    pub speed: bool,
    /// A hard limit of the bitrate over each second, on top of the average.
    pub cap: bool,
}

impl Tuning {
    /// What a stream uses. Low-latency rate control is Apple silicon's
    /// mode: on Intel Macs it slows the encoder tenfold (`tdm-send --bench`
    /// on a MacBookPro14,2: 5 fps in 4K instead of 54) for no shorter delay.
    pub const STREAM: Tuning =
        Tuning { low_latency: cfg!(target_arch = "aarch64"), real_time: true, speed: false, cap: false };
}

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    output: Arc<Output>,
    /// The next frame is a keyframe (the iMac asked for one).
    force_key: AtomicBool,
    /// The last captured frame, re-encoded when a keyframe is asked for
    /// while the screen does not change (ScreenCaptureKit then sends none).
    last: Mutex<Option<(CFRetained<CVImageBuffer>, Instant)>>,
    lock: Mutex<()>,
    epoch: Instant,
    /// VideoToolbox uses the GPU's encoder (false: software).
    pub hardware: Option<bool>,
}

// SAFETY: VTCompressionSession and CVImageBuffer are CoreFoundation objects
// that may be used from any thread; encode calls are serialized by `lock`.
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

fn set(session: &VTCompressionSession, key: &CFString, value: &CFType) -> Result<(), String> {
    // SAFETY: a compression session is a VTSession.
    let status = unsafe { VTSessionSetProperty(session.as_ref(), key, Some(value)) };
    if status != 0 {
        return Err(format!("VTSessionSetProperty {key}: {status}"));
    }
    Ok(())
}

/// VideoToolbox's output callback: one compressed frame.
unsafe extern "C-unwind" fn on_encoded(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if status != 0 || sample.is_null() {
        return;
    }
    // SAFETY: refcon is the Output the session was created with, alive as
    // long as the session; sample is valid for the call.
    let (output, sample) = unsafe { (&*(refcon as *const Output), &*sample) };
    // The frame's capture time in microseconds from the epoch; the RTP
    // timestamp is the same on a 90 kHz clock.
    let captured_us = frame_refcon as usize as u64;
    let ts = (captured_us * 9 / 100) as u32;
    let keyframe = unsafe { sample.sample_attachments_array(false) }
        .and_then(|a| {
            let dict = unsafe { a.cast_unchecked::<CFDictionary>() }.get(0)?;
            let dict = unsafe { dict.cast_unchecked::<CFString, CFType>() };
            dict.get(unsafe { kCMSampleAttachmentKey_NotSync })
        })
        .and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()))
        .is_none_or(|not_sync| !not_sync);

    let mut nals: Vec<Vec<u8>> = Vec::new();
    let mut length_size = 4usize;
    if let Some(desc) = unsafe { sample.format_description() } {
        let mut count = 0usize;
        let mut header: i32 = 4;
        let mut i = 0usize;
        loop {
            let (mut ptr, mut size): (*const u8, usize) = (std::ptr::null(), 0);
            let s = unsafe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(&desc, i, &mut ptr, &mut size, &mut count, &mut header)
            };
            if s != 0 || ptr.is_null() {
                break;
            }
            if keyframe {
                nals.push(unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec());
            }
            i += 1;
            if i >= count {
                break;
            }
        }
        length_size = header.clamp(1, 4) as usize;
    }

    let Some(block) = (unsafe { sample.data_buffer() }) else { return };
    let len = unsafe { block.data_length() };
    let mut data = vec![0u8; len];
    let Some(dst) = NonNull::new(data.as_mut_ptr().cast::<c_void>()) else { return };
    if unsafe { block.copy_data_bytes(0, len, dst) } != 0 {
        return;
    }
    // Length-prefixed NAL units (AVCC) into separate units.
    let mut i = 0;
    while i + length_size <= data.len() {
        let n = data[i..i + length_size].iter().fold(0usize, |a, &b| a << 8 | b as usize);
        i += length_size;
        if n == 0 || i + n > data.len() {
            break;
        }
        nals.push(data[i..i + n].to_vec());
        i += n;
    }
    let refs: Vec<&[u8]> = nals.iter().map(|n| n.as_slice()).collect();
    output.rtp.lock().unwrap().nal_units(&refs, ts);
    output.sent.fetch_add(1, Ordering::Relaxed);
    output.bytes.fetch_add(len as u64, Ordering::Relaxed);
    let now_us = output.epoch.elapsed().as_micros() as u64;
    output.encode_us.fetch_add(now_us.saturating_sub(captured_us), Ordering::Relaxed);
}

impl Encoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        output: Arc<Output>,
        tuning: Tuning,
    ) -> Result<Encoder, String> {
        let epoch = output.epoch;
        unsafe {
            let low_latency = CFDictionary::<CFString, CFType>::from_slices(
                &[kVTVideoEncoderSpecification_EnableLowLatencyRateControl],
                &[CFBoolean::new(true).as_ref()],
            );
            let mut session: *mut VTCompressionSession = std::ptr::null_mut();
            let status = VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kCMVideoCodecType_H264,
                tuning.low_latency.then(|| low_latency.as_opaque()),
                None,
                None,
                Some(on_encoded),
                Arc::as_ptr(&output) as *mut c_void,
                NonNull::from(&mut session),
            );
            if status != 0 || session.is_null() {
                return Err(format!("VideoToolbox cannot create an H.264 encoder ({status})"));
            }
            let session = CFRetained::from_raw(NonNull::new_unchecked(session));
            let t = CFBoolean::new(true).as_ref();
            let f = CFBoolean::new(false).as_ref();
            set(&session, kVTCompressionPropertyKey_RealTime, if tuning.real_time { t } else { f })?;
            if tuning.speed {
                set(&session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, t)?;
            }
            if tuning.cap {
                let bytes = CFNumber::new_i64(bitrate as i64 / 8);
                let secs = CFNumber::new_f64(1.0);
                let limits = CFArray::from_objects(&[bytes.as_ref() as &CFType, secs.as_ref()]);
                set(&session, kVTCompressionPropertyKey_DataRateLimits, limits.as_ref())?;
            }
            set(&session, kVTCompressionPropertyKey_AllowFrameReordering, f)?;
            set(&session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel.as_ref())?;
            set(&session, kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CAVLC.as_ref())?;
            set(&session, kVTCompressionPropertyKey_AverageBitRate, CFNumber::new_i64(bitrate as i64).as_ref())?;
            set(&session, kVTCompressionPropertyKey_ExpectedFrameRate, CFNumber::new_i32(fps as i32).as_ref())?;
            // Keyframes when the iMac asks (after loss, or when it starts).
            set(&session, kVTCompressionPropertyKey_MaxKeyFrameInterval, CFNumber::new_i32(fps as i32 * 10).as_ref())?;
            set(&session, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref())?;
            set(&session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2.as_ref())?;
            set(&session, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref())?;
            session.prepare_to_encode_frames();
            let mut hw: *const CFBoolean = std::ptr::null();
            let hardware = (VTSessionCopyProperty(
                session.as_ref(),
                kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                None,
                (&mut hw as *mut *const CFBoolean).cast(),
            ) == 0
                && !hw.is_null())
            .then(|| CFRetained::from_raw(NonNull::new_unchecked(hw as *mut CFBoolean)).as_bool());
            Ok(Encoder {
                session,
                output,
                force_key: AtomicBool::new(true),
                last: Mutex::new(None),
                lock: Mutex::new(()),
                epoch,
                hardware,
            })
        }
    }

    /// Encodes a captured frame; its RTP timestamp is the capture time on a
    /// 90 kHz clock from the epoch (the clock probes' zero).
    pub fn encode(&self, image: &CVImageBuffer, captured: Instant) {
        let _guard = self.lock.lock().unwrap();
        let captured_us = captured.duration_since(self.epoch).as_micros() as u64;
        let key = self.force_key.swap(false, Ordering::Relaxed);
        let props = key.then(|| unsafe {
            CFDictionary::<CFString, CFType>::from_slices(
                &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                &[CFBoolean::new(true).as_ref()],
            )
        });
        let pts = unsafe { CMTime::new(captured.duration_since(self.epoch).as_micros() as i64, 1_000_000) };
        let invalid = unsafe { CMTime::new(0, 0) };
        unsafe {
            let _ = self.session.encode_frame(
                image,
                pts,
                invalid,
                props.as_deref().map(|d| d.as_opaque()),
                captured_us as usize as *mut c_void,
                std::ptr::null_mut(),
            );
        }
    }

    /// A frame captured at `at`.
    fn captured_at(&self, image: CFRetained<CVImageBuffer>, at: Instant) {
        self.encode(&image, at);
        *self.last.lock().unwrap() = Some((image, at));
    }

    /// The iMac asked for a keyframe: the next frame is one, and if the
    /// screen has been still for 100 ms the last frame is encoded again,
    /// stamped `now`.
    fn keyframe_at(&self, now: Instant) {
        self.force_key.store(true, Ordering::Relaxed);
        let last = self.last.lock().unwrap().clone();
        if let Some((image, at)) = last {
            if at.elapsed().as_millis() >= 100 {
                self.encode(&image, now);
            }
        }
    }

}

/// Width beyond which a frame is sent as two halves.
pub const MAX_ENCODE_WIDTH: u32 = 4096;

/// A pool of IOSurface-backed NV12 buffers.
fn nv12_pool(width: u32, height: u32) -> Result<CFRetained<CVPixelBufferPool>, String> {
    unsafe {
        let empty = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        let attrs = CFDictionary::<CFString, CFType>::from_slices(
            &[
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferWidthKey,
                kCVPixelBufferHeightKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ],
            &[
                CFNumber::new_i64(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i64).as_ref(),
                CFNumber::new_i64(width as i64).as_ref(),
                CFNumber::new_i64(height as i64).as_ref(),
                empty.as_ref(),
            ],
        );
        let mut pool: *mut CVPixelBufferPool = std::ptr::null_mut();
        let s = CVPixelBufferPool::create(None, None, Some(attrs.as_opaque()), NonNull::from(&mut pool));
        if s != 0 || pool.is_null() {
            return Err(format!("cannot create a {width}x{height} buffer pool ({s})"));
        }
        Ok(CFRetained::from_raw(NonNull::new_unchecked(pool)))
    }
}

/// A captured picture and when it arrived.
type Captured = (CFRetained<CVImageBuffer>, Instant);

/// The newest picture of each part from ScreenCaptureKit, not yet taken.
struct Slot {
    frames: Mutex<Vec<Option<Captured>>>,
    ready: Condvar,
    quit: AtomicBool,
}

// SAFETY: a CVImageBuffer is reference counted and may be released and
// encoded on any thread.
unsafe impl Send for Slot {}
unsafe impl Sync for Slot {}

/// The encoders and what they share with the threads.
struct Parts {
    parts: Vec<Encoder>,
    /// Pictures ScreenCaptureKit delivered (all parts), and those replaced
    /// by a newer one before they were taken.
    delivered: AtomicU32,
    dropped: AtomicU32,
    /// Pictures handed to VideoToolbox, and the microseconds that took.
    submitted: AtomicU32,
    submit_us: AtomicU64,
}

/// A picture on its way to the thread of its part.
struct Picture(CFRetained<CVImageBuffer>, Instant);

// SAFETY: as for Slot.
unsafe impl Send for Picture {}

impl Parts {
    /// Hands a picture to part `k`'s encoder. VideoToolbox's call returns
    /// only once the picture is encoded on some Macs, so it is timed.
    fn submit(&self, k: usize, image: CFRetained<CVImageBuffer>, at: Instant) {
        let t = Instant::now();
        self.parts[k].captured_at(image, at);
        self.submit_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.submitted.fetch_add(1, Ordering::Relaxed);
    }
}

/// What `--stats` shows of the last interval.
pub struct Stats {
    /// Frames ScreenCaptureKit delivered (per part).
    pub delivered: u32,
    /// Frames dropped because a newer one arrived while the encoders were busy.
    pub dropped: u32,
    /// Frames encoded and sent, and their bytes (all parts).
    pub sent: u32,
    pub bytes: u64,
    /// Mean milliseconds handing a picture to VideoToolbox, and from
    /// capture to encoded.
    pub submit_ms: f64,
    pub encode_ms: f64,
}

/// The video of a session: one encoder, or one per half of a wide frame.
///
/// ScreenCaptureKit delivers each half as a stream of its own, drawn by
/// WindowServer straight into the encoder's input: copying halves out of
/// a whole frame on the CPU took 10 ms per half on a MacBookPro14,2 (the
/// GPU's fresh pixels read slowly), and on its busy GPU 18 ms.
///
/// A worker waits until every encoder is idle, then takes the newest
/// picture of each part and stamps them alike. A part with nothing new
/// (ScreenCaptureKit sends nothing for a half that did not change) is
/// encoded again from its last picture, so the iMac always gets both
/// halves of a frame. ScreenCaptureKit's callbacks only queue, and return
/// at once.
pub struct Video {
    inner: Arc<Parts>,
    slot: Arc<Slot>,
    /// The worker first, then the parts' threads.
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Video {
    /// Encoders for `width` x `height` frames, sending to `dst` (and the
    /// next port for a second half).
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        dst: std::net::SocketAddrV4,
        epoch: Instant,
    ) -> Result<Video, String> {
        let n = if width > MAX_ENCODE_WIDTH { 2 } else { 1 };
        let mut parts = Vec::new();
        for k in 0..n {
            let to = std::net::SocketAddrV4::new(*dst.ip(), dst.port() + k as u16);
            let output = Arc::new(Output {
                rtp: Mutex::new(Rtp::new(to).map_err(|e| format!("RTP: {e}"))?),
                epoch,
                sent: Default::default(),
                bytes: Default::default(),
                encode_us: Default::default(),
            });
            // The bitrate is shared between the halves.
            parts.push(Encoder::new(width / n, height, fps, bitrate / n, output, Tuning::STREAM)?);
        }
        let inner = Arc::new(Parts {
            parts,
            delivered: Default::default(),
            dropped: Default::default(),
            submitted: Default::default(),
            submit_us: Default::default(),
        });
        let slot = Arc::new(Slot {
            frames: Mutex::new((0..n).map(|_| None).collect()),
            ready: Condvar::new(),
            quit: AtomicBool::new(false),
        });
        let spawn = |name: String, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new().name(name).spawn(f).map_err(|e| format!("encoder thread: {e}"))
        };

        // Each part's thread says when it is idle and encodes what it gets.
        let mut to_part = Vec::new();
        let mut idle = Vec::new();
        let mut threads = Vec::new();
        for k in 0..n as usize {
            let (tx, rx) = sync_channel::<Picture>(0);
            let (idle_tx, idle_rx) = channel::<()>();
            to_part.push(tx);
            idle.push(idle_rx);
            let inner = inner.clone();
            threads.push(spawn(
                format!("retinet-encode-{k}"),
                Box::new(move || loop {
                    let _ = idle_tx.send(());
                    let Ok(Picture(image, at)) = rx.recv() else { return };
                    inner.submit(k, image, at);
                }),
            )?);
        }

        let worker = {
            let slot = slot.clone();
            spawn(
                "retinet-encode".into(),
                Box::new(move || {
                    let mut last: Vec<Option<CFRetained<CVImageBuffer>>> = (0..n).map(|_| None).collect();
                    loop {
                        for i in &idle {
                            if i.recv().is_err() {
                                return;
                            }
                        }
                        // The newest pictures, once every part has one.
                        let (new, at) = {
                            let mut frames = slot.frames.lock().unwrap();
                            loop {
                                if slot.quit.load(Ordering::Relaxed) {
                                    return;
                                }
                                let complete = frames.iter().zip(&last).all(|(f, l)| f.is_some() || l.is_some());
                                if complete && frames.iter().any(Option::is_some) {
                                    let at = frames.iter().flatten().map(|f| f.1).max().unwrap();
                                    let new: Vec<_> = frames.iter_mut().map(|f| f.take().map(|f| f.0)).collect();
                                    break (new, at);
                                }
                                frames = slot.ready.wait(frames).unwrap();
                            }
                        };
                        for ((tx, l), f) in to_part.iter().zip(&mut last).zip(new) {
                            if let Some(f) = f {
                                *l = Some(f);
                            }
                            let image = l.clone().expect("every part has a picture");
                            let _ = tx.send(Picture(image, at));
                        }
                    }
                }),
            )?
        };
        let mut workers = vec![worker];
        workers.extend(threads);
        Ok(Video { inner, slot, workers })
    }

    /// Pictures side by side per frame.
    pub fn parts(&self) -> usize {
        self.inner.parts.len()
    }

    /// Every part encodes on the GPU (false: one at least on the CPU).
    pub fn hardware(&self) -> Option<bool> {
        self.inner.parts.iter().map(|p| p.hardware).try_fold(true, |a, h| h.map(|h| a && h))
    }

    /// A picture of part `k` from ScreenCaptureKit: queued for the worker,
    /// replacing one it has not taken yet.
    pub fn captured(&self, k: usize, image: CFRetained<CVImageBuffer>) {
        let now = Instant::now();
        self.inner.delivered.fetch_add(1, Ordering::Relaxed);
        let old = self.slot.frames.lock().unwrap()[k].replace((image, now));
        if old.is_some() {
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.slot.ready.notify_one();
        // `old` is released here, outside the lock.
    }

    pub fn keyframe(&self) {
        let now = Instant::now();
        for p in &self.inner.parts {
            p.keyframe_at(now);
        }
    }

    /// The counters since the last call.
    pub fn take_stats(&self) -> Stats {
        let v = &self.inner;
        let o = &v.parts[0].output;
        let n = v.parts.len() as u32;
        let bytes = v.parts.iter().map(|p| p.output.bytes.swap(0, Ordering::Relaxed)).sum();
        for p in &v.parts[1..] {
            p.output.sent.swap(0, Ordering::Relaxed);
            p.output.encode_us.swap(0, Ordering::Relaxed);
        }
        let sent = o.sent.swap(0, Ordering::Relaxed);
        let submitted = v.submitted.swap(0, Ordering::Relaxed).max(1) as f64;
        Stats {
            delivered: v.delivered.swap(0, Ordering::Relaxed) / n,
            dropped: v.dropped.swap(0, Ordering::Relaxed) / n,
            sent,
            bytes,
            submit_ms: v.submit_us.swap(0, Ordering::Relaxed) as f64 / 1e3 / submitted,
            encode_ms: o.encode_us.swap(0, Ordering::Relaxed) as f64 / 1e3 / sent.max(1) as f64,
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.slot.quit.store(true, Ordering::Relaxed);
        self.slot.ready.notify_one();
        // The worker ends first and drops the parts' queues, which ends
        // their threads.
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

/// Measures this Mac's encoder without capture or network: what
/// `tdm-send --bench` prints.
pub fn bench(out: &mut dyn FnMut(&str)) -> Result<(), String> {
    const SECS: f64 = 3.0;
    let fps = 60;
    let st = Tuning::STREAM;
    let other_latency = Tuning { low_latency: !st.low_latency, ..st };
    let speed = Tuning { speed: true, ..st };
    let cap = Tuning { cap: true, ..st };
    let both = Tuning { speed: true, cap: true, ..st };
    // (name, width, height, encoders in parallel, settings, busy picture, Mb/s)
    let runs: [(&str, u32, u32, usize, Tuning, bool, u32); 9] = [
        ("4K, stream settings", 3840, 2160, 1, st, false, 50),
        ("4K, low-latency rate control switched", 3840, 2160, 1, other_latency, false, 50),
        ("5K halves, stream settings", 2560, 2880, 2, st, false, 50),
        ("5K halves, speed over quality", 2560, 2880, 2, speed, false, 50),
        ("5K halves, busy picture, stream settings", 2560, 2880, 2, st, true, 50),
        ("5K halves, busy picture, speed over quality", 2560, 2880, 2, speed, true, 50),
        ("5K halves, busy picture, bitrate capped", 2560, 2880, 2, cap, true, 50),
        ("5K halves, busy picture, speed and cap", 2560, 2880, 2, both, true, 50),
        ("5K halves, busy picture, 100 Mb/s", 2560, 2880, 2, st, true, 100),
    ];
    for (name, w, h, n, tuning, busy, mbps) in runs {
        let bitrate = mbps * 1_000_000;
        let frames = test_frames(w, h, busy)?;
        let epoch = Instant::now();
        let mut encoders = Vec::new();
        for _ in 0..n {
            let output = Arc::new(Output {
                // The discard port: the frames go nowhere.
                rtp: Mutex::new(Rtp::new("127.0.0.1:9".parse().unwrap()).map_err(|e| format!("RTP: {e}"))?),
                epoch,
                sent: Default::default(),
                bytes: Default::default(),
                encode_us: Default::default(),
            });
            match Encoder::new(w, h, fps, bitrate / n as u32, output, tuning) {
                Ok(e) => encoders.push(e),
                Err(e) => {
                    out(&format!("{name}: {e}"));
                    break;
                }
            }
        }
        if encoders.len() < n {
            continue;
        }
        let hardware = encoders.iter().all(|e| e.hardware == Some(true));
        let calls: Vec<(u32, f64)> = std::thread::scope(|sc| {
            let threads: Vec<_> = encoders
                .iter()
                .map(|e| {
                    let frames = &frames;
                    sc.spawn(move || {
                        let start = Instant::now();
                        let (mut submitted, mut call) = (0u32, 0f64);
                        while start.elapsed().as_secs_f64() < SECS {
                            // At most 3 frames in flight, as a stream keeps.
                            while submitted > e.output.sent.load(Ordering::Relaxed) + 3
                                && start.elapsed().as_secs_f64() < SECS + 1.0
                            {
                                std::thread::sleep(std::time::Duration::from_micros(200));
                            }
                            let t = Instant::now();
                            e.encode(&frames.0[submitted as usize % frames.0.len()], t);
                            call += t.elapsed().as_secs_f64();
                            submitted += 1;
                        }
                        (submitted, call)
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        for e in &encoders {
            // SAFETY: an invalid time completes every pending frame.
            unsafe { e.session.complete_frames(kCMTimeInvalid) };
        }
        let sent: u32 = encoders.iter().map(|e| e.output.sent.load(Ordering::Relaxed)).min().unwrap_or(0);
        let latency: f64 = encoders
            .iter()
            .map(|e| e.output.encode_us.load(Ordering::Relaxed) as f64 / 1e3 / e.output.sent.load(Ordering::Relaxed).max(1) as f64)
            .fold(0.0, f64::max);
        let submitted: u32 = calls.iter().map(|c| c.0).sum();
        let call_ms = calls.iter().map(|c| c.1).sum::<f64>() * 1e3 / submitted.max(1) as f64;
        out(&format!(
            "{name}: {:.1} fps, {:.0} Mb/s, encode call {call_ms:.1} ms, submit to encoded {latency:.1} ms, {}",
            sent as f64 / SECS,
            encoders.iter().map(|e| e.output.bytes.load(Ordering::Relaxed)).sum::<u64>() as f64 * 8.0 / SECS / 1e6,
            if hardware { "hardware" } else { "SOFTWARE" },
        ));
    }

    Ok(())
}

/// Four NV12 frames like a desktop: flat colour with a block of detail
/// that moves from one to the next; when `busy`, the detail covers most of
/// the frame, as in a full-screen animation.
fn test_frames(width: u32, height: u32, busy: bool) -> Result<TestFrames, String> {
    let pool = nv12_pool(width, height)?;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    (0..4)
        .map(|f| unsafe {
            let mut buf: *mut CVPixelBuffer = std::ptr::null_mut();
            if CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut buf)) != 0 || buf.is_null() {
                return Err("cannot allocate a test frame".to_string());
            }
            let buf = CFRetained::from_raw(NonNull::new_unchecked(buf));
            CVPixelBufferLockBaseAddress(&buf, CVPixelBufferLockFlags(0));
            let (w, h) = (width as usize, height as usize);
            let ((bw, bh), (x0, y0)) = if busy {
                ((w * 2 / 3, h * 2 / 3), (f * w / 12, f * h / 12))
            } else {
                ((w / 3, h / 3), (f * w / 6, f * h / 6))
            };
            for plane in 0..2 {
                let base = CVPixelBufferGetBaseAddressOfPlane(&buf, plane) as *mut u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&buf, plane);
                let rows = CVPixelBufferGetHeightOfPlane(&buf, plane);
                let sub = if plane == 0 { 1 } else { 2 };
                for y in 0..rows {
                    let row = std::slice::from_raw_parts_mut(base.add(y * stride), stride);
                    row.fill(if plane == 0 { 180 } else { 128 });
                    if (y0 / sub..(y0 + bh) / sub).contains(&y) {
                        for b in &mut row[x0..(x0 + bw).min(stride)] {
                            seed ^= seed << 13;
                            seed ^= seed >> 7;
                            seed ^= seed << 17;
                            *b = 16 + (seed % 220) as u8;
                        }
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(&buf, CVPixelBufferLockFlags(0));
            Ok(buf)
        })
        .collect::<Result<_, _>>()
        .map(TestFrames)
}

struct TestFrames(Vec<CFRetained<CVPixelBuffer>>);

// SAFETY: the frames are only read once filled; CoreVideo buffers are
// reference counted and may be encoded from any thread.
unsafe impl Sync for TestFrames {}
unsafe impl Send for TestFrames {}
