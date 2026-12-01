// SPDX-License-Identifier: MIT
//! H.264 with VideoToolbox in its low-latency mode (no frame reordering,
//! CAVLC so the iMac decodes faster, BT.709), straight to RTP: the output
//! callback sends each frame as it comes out of the encoder, with SPS and
//! PPS in front of every keyframe.

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    kCMSampleAttachmentKey_NotSync, kCMVideoCodecType_H264, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
};
use objc2_core_video::{
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, CVImageBuffer,
};
use objc2_video_toolbox::{
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_H264EntropyMode, kVTCompressionPropertyKey_MaxKeyFrameInterval,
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
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tdm_proto::Rtp;

/// What the output callback needs, shared with it through the session's
/// reference constant.
pub struct Output {
    pub rtp: Mutex<Rtp>,
    pub epoch: Instant,
    /// Frames ScreenCaptureKit delivered.
    pub captured: AtomicU32,
    /// Frames encoded and sent, their bytes, and the sum of their encoding
    /// times (capture to encoder output) in microseconds.
    pub sent: AtomicU32,
    pub bytes: AtomicU64,
    pub encode_us: AtomicU64,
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
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32, output: Arc<Output>) -> Result<Encoder, String> {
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
                Some(low_latency.as_opaque()),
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
            set(&session, kVTCompressionPropertyKey_RealTime, t)?;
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

    pub fn captured(&self, image: CFRetained<CVImageBuffer>) {
        let now = Instant::now();
        self.output.captured.fetch_add(1, Ordering::Relaxed);
        self.encode(&image, now);
        *self.last.lock().unwrap() = Some((image, now));
    }

    /// The iMac asked for a keyframe: the next frame is one, and if the
    /// screen has been still for 100 ms the last frame is encoded again now.
    pub fn keyframe(&self) {
        self.force_key.store(true, Ordering::Relaxed);
        let last = self.last.lock().unwrap().clone();
        if let Some((image, at)) = last {
            if at.elapsed().as_millis() >= 100 {
                self.encode(&image, Instant::now());
            }
        }
    }

    pub fn output(&self) -> &Output {
        &self.output
    }
}
