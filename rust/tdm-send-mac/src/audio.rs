// SPDX-License-Identifier: MIT
//! The Mac's sound on the iMac's speakers, sent as the Linux sender sends
//! it: RTP L16 (big-endian 16-bit PCM, 48 kHz stereo, payload type 96) on
//! UDP PORT+10, in 5 ms packets. The iMac plays it through a 40 ms buffer.
//! The samples come from a Core Audio tap (tap.rs) or ScreenCaptureKit, as
//! 32-bit float at their device's rate, resampled to 48 kHz here.

use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, CMAudioFormatDescriptionGetStreamBasicDescription,
    CMBlockBuffer, CMSampleBuffer,
};
use std::net::{SocketAddrV4, UdpSocket};
use std::ptr::NonNull;

const RATE: f64 = 48_000.0;
/// 5 ms at 48 kHz.
const PACKET_FRAMES: usize = 240;
/// Two channels of 16 bits.
const FRAME_BYTES: usize = 4;
/// kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved.
const FLOAT: u32 = 1 << 0;
const NON_INTERLEAVED: u32 = 1 << 5;

/// RTP L16 packetizer for the iMac's speakers.
pub struct Speaker {
    sock: UdpSocket,
    dst: SocketAddrV4,
    seq: u16,
    ts: u32,
    ssrc: u32,
    pending: Vec<u8>, // big-endian samples not yet sent
    pkt: Vec<u8>,
    warned: bool,
    resampler: Resampler,
    /// Applied to every sample: the Mac's volume when the sound is tapped.
    gain: f32,
}

/// Linear resampling to 48 kHz, continuous across buffers.
#[derive(Default)]
struct Resampler {
    /// Position in [previous frame, this buffer...], in input frames.
    pos: f64,
    prev: (f32, f32),
}

impl Resampler {
    fn run(&mut self, rate: f64, frames: &[(f32, f32)], out: &mut Vec<(f32, f32)>) {
        if rate == RATE || frames.is_empty() {
            out.extend_from_slice(frames);
            return;
        }
        let step = rate / RATE;
        let at = |i: usize| if i == 0 { self.prev } else { frames[i - 1] };
        let end = frames.len() as f64; // the last frame's index in the sequence
        while self.pos < end {
            let i = self.pos.floor() as usize;
            let f = (self.pos - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            out.push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f));
            self.pos += step;
        }
        self.pos -= end;
        self.prev = frames[frames.len() - 1];
    }
}

impl Speaker {
    pub fn new(dst: SocketAddrV4) -> std::io::Result<Speaker> {
        Ok(Speaker {
            sock: UdpSocket::bind("0.0.0.0:0")?,
            dst,
            seq: 0,
            ts: 0,
            ssrc: std::process::id().wrapping_mul(2654435761),
            pending: Vec::new(),
            pkt: Vec::new(),
            warned: false,
            resampler: Resampler::default(),
            gain: 1.0,
        })
    }

    pub fn set_gain(&mut self, gain: f32) {
        self.gain = gain;
    }

    /// Adds stereo frames at 48 kHz; sends whole 5 ms packets.
    fn push(&mut self, frames: impl Iterator<Item = (f32, f32)>) {
        let g = self.gain;
        let s16 = |v: f32| (((v * g).clamp(-1.0, 1.0) * 32767.0).round() as i16).to_be_bytes();
        for (l, r) in frames {
            self.pending.extend_from_slice(&s16(l));
            self.pending.extend_from_slice(&s16(r));
        }
        let size = PACKET_FRAMES * FRAME_BYTES;
        let mut sent = 0;
        while self.pending.len() - sent >= size {
            self.pkt.clear();
            self.pkt.extend_from_slice(&[0x80, 96]);
            self.pkt.extend_from_slice(&self.seq.to_be_bytes());
            self.pkt.extend_from_slice(&self.ts.to_be_bytes());
            self.pkt.extend_from_slice(&self.ssrc.to_be_bytes());
            self.pkt.extend_from_slice(&self.pending[sent..sent + size]);
            let _ = self.sock.send_to(&self.pkt, self.dst);
            self.seq = self.seq.wrapping_add(1);
            self.ts = self.ts.wrapping_add(PACKET_FRAMES as u32);
            sent += size;
        }
        self.pending.drain(..sent);
    }

    fn warn(&mut self, what: &str) {
        if !self.warned {
            eprintln!("tdm-send: the Mac's sound is not sent: {what}");
            self.warned = true;
        }
    }

    /// Sends the samples of `list`, laid out as `asbd` says.
    ///
    /// # Safety
    /// `list` holds `mNumberBuffers` buffers of valid samples.
    pub unsafe fn send_list(&mut self, list: &AudioBufferList, asbd: &AudioStreamBasicDescription) {
        if asbd.mFormatFlags & FLOAT == 0 || asbd.mBitsPerChannel != 32 || asbd.mSampleRate <= 0.0 {
            let what = format!(
                "{} Hz, {} bits{}",
                asbd.mSampleRate,
                asbd.mBitsPerChannel,
                if asbd.mFormatFlags & FLOAT == 0 { ", integer" } else { "" }
            );
            self.warn(&what);
            return;
        }
        let interleaved = asbd.mFormatFlags & NON_INTERLEAVED == 0;
        let channels = asbd.mChannelsPerFrame.max(1) as usize;
        let n = list.mNumberBuffers as usize;
        // SAFETY: as the caller promises.
        let bufs = unsafe { std::slice::from_raw_parts(list.mBuffers.as_ptr(), n) };
        let floats = |i: usize| -> &[f32] {
            match bufs.get(i) {
                Some(b) if !b.mData.is_null() => unsafe {
                    std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4)
                },
                _ => &[],
            }
        };
        let frames: Vec<(f32, f32)> = if interleaved {
            let r = if channels > 1 { 1 } else { 0 };
            floats(0).chunks_exact(channels).map(|f| (f[0], f[r])).collect()
        } else {
            let l = floats(0);
            let r = if n > 1 { floats(1) } else { l };
            l.iter().zip(r).map(|(&a, &b)| (a, b)).collect()
        };
        let mut out = Vec::with_capacity(frames.len() * 2);
        self.resampler.run(asbd.mSampleRate, &frames, &mut out);
        self.push(out.into_iter());
    }

    /// Sends one ScreenCaptureKit audio buffer.
    pub fn send(&mut self, sample: &CMSampleBuffer) {
        // SAFETY: the format description and buffer list belong to the
        // sample buffer, valid for this call; the block buffer keeps the
        // samples alive while they are read.
        unsafe {
            let Some(desc) = sample.format_description() else { return };
            let asbd: *const AudioStreamBasicDescription = CMAudioFormatDescriptionGetStreamBasicDescription(&desc);
            let Some(asbd) = asbd.as_ref() else { return };

            let mut needed = 0usize;
            sample.audio_buffer_list_with_retained_block_buffer(
                &mut needed,
                std::ptr::null_mut(),
                0,
                None,
                None,
                0,
                std::ptr::null_mut(),
            );
            if needed == 0 {
                return;
            }
            // u64 storage: the list must be 8-byte aligned.
            let mut storage = vec![0u64; needed.div_ceil(8)];
            let list = storage.as_mut_ptr() as *mut AudioBufferList;
            let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
            if sample.audio_buffer_list_with_retained_block_buffer(
                std::ptr::null_mut(),
                list,
                needed,
                None,
                None,
                kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
                &mut block,
            ) != 0
            {
                return;
            }
            let _block = NonNull::new(block).map(|b| CFRetained::from_raw(b));
            self.send_list(&*list, asbd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    #[test]
    fn resampling_keeps_the_rate() {
        let mut r = Resampler::default();
        let mut out = Vec::new();
        // One second at 44.1 kHz, in 441-frame buffers: about 48000 frames out.
        for _ in 0..100 {
            r.run(44_100.0, &vec![(0.5, -0.5); 441], &mut out);
        }
        assert!((out.len() as i64 - 48_000).abs() <= 2, "{}", out.len());
        assert!(out[100..].iter().all(|&(l, r)| (l - 0.5).abs() < 1e-6 && (r + 0.5).abs() < 1e-6));
    }
}
