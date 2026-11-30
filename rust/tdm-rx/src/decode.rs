// SPDX-License-Identifier: MIT
//! H.264/HEVC decoding with libavcodec, tuned for latency: slice threads
//! (the sender cuts every frame into slices, one per core), never frame
//! threads (each adds a frame of delay), and low-delay output (no
//! reordering: the stream has no B frames).

use crate::av::*;
use std::ptr;

const PADDING: usize = AV_INPUT_BUFFER_PADDING_SIZE as usize;

/// A decoded picture; freed on drop.
pub struct Picture(pub *mut AVFrame);

// The frame is handed from the decode thread to the display thread and
// only ever used by one at a time.
unsafe impl Send for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe { av_frame_free(&mut self.0) };
    }
}

impl Picture {
    pub fn frame(&self) -> &AVFrame {
        unsafe { &*self.0 }
    }
}

pub struct Decoder {
    ctx: *mut AVCodecContext,
    pkt: *mut AVPacket,
    buf: Vec<u8>,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(hevc: bool, threads: i32) -> Result<Decoder, String> {
        unsafe {
            // The bindings describe libavcodec 60 (FFmpeg 6); structure
            // layouts differ in other major versions.
            let major = avcodec_version() >> 16;
            if major != 60 {
                return Err(format!("built for libavcodec 60, found {major}"));
            }
            let id = if hevc { AVCodecID_AV_CODEC_ID_HEVC } else { AVCodecID_AV_CODEC_ID_H264 };
            let codec = avcodec_find_decoder(id);
            if codec.is_null() {
                return Err("libavcodec has no decoder for this codec".into());
            }
            let ctx = avcodec_alloc_context3(codec);
            (*ctx).thread_count = threads;
            (*ctx).thread_type = FF_THREAD_SLICE as i32;
            (*ctx).flags |= AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx).flags2 |= AV_CODEC_FLAG2_FAST as i32;
            if avcodec_open2(ctx, codec, ptr::null_mut()) < 0 {
                return Err("cannot open the decoder".into());
            }
            Ok(Decoder { ctx, pkt: av_packet_alloc(), buf: Vec::new() })
        }
    }

    /// Decodes one access unit; returns its picture, if one came out.
    pub fn decode(&mut self, au: &[u8]) -> Option<Picture> {
        // libavcodec reads up to PADDING bytes past the end.
        self.buf.clear();
        self.buf.extend_from_slice(au);
        self.buf.resize(au.len() + PADDING, 0);
        unsafe {
            (*self.pkt).data = self.buf.as_mut_ptr();
            (*self.pkt).size = au.len() as i32;
            if avcodec_send_packet(self.ctx, self.pkt) < 0 {
                return None;
            }
            let mut last = None;
            loop {
                let f = av_frame_alloc();
                if avcodec_receive_frame(self.ctx, f) < 0 {
                    let mut f = f;
                    av_frame_free(&mut f);
                    break;
                }
                last = Some(Picture(f));
            }
            last
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            av_packet_free(&mut self.pkt);
            avcodec_free_context(&mut self.ctx);
        }
    }
}
