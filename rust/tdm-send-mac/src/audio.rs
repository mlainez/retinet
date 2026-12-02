// SPDX-License-Identifier: MIT
//! The Mac's sound on the iMac's speakers. ScreenCaptureKit delivers what
//! the Mac plays (32-bit float, 48 kHz stereo); it is sent as the Linux
//! sender sends it: RTP L16 (big-endian 16-bit PCM, payload type 96) on UDP
//! PORT+10, in 5 ms packets. The iMac plays it through a 40 ms buffer.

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
        })
    }

    /// Adds stereo frames; sends whole 5 ms packets.
    fn push(&mut self, frames: impl Iterator<Item = (f32, f32)>) {
        let s16 = |v: f32| ((v.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_be_bytes();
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

    /// Sends one ScreenCaptureKit audio buffer.
    pub fn send(&mut self, sample: &CMSampleBuffer) {
        // SAFETY: the format description and buffer list belong to the
        // sample buffer, valid for this call; the block buffer keeps the
        // samples alive while they are read.
        unsafe {
            let Some(desc) = sample.format_description() else { return };
            let asbd: *const AudioStreamBasicDescription = CMAudioFormatDescriptionGetStreamBasicDescription(&desc);
            let Some(asbd) = asbd.as_ref() else { return };
            if asbd.mFormatFlags & FLOAT == 0 || asbd.mBitsPerChannel != 32 || asbd.mSampleRate != RATE {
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
            let n = (*list).mNumberBuffers as usize;
            let bufs = std::slice::from_raw_parts((*list).mBuffers.as_ptr(), n);
            let floats = |i: usize| -> &[f32] {
                match bufs.get(i) {
                    Some(b) if !b.mData.is_null() => {
                        std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4)
                    }
                    _ => &[],
                }
            };
            if interleaved {
                let s = floats(0);
                let r = if channels > 1 { 1 } else { 0 };
                self.push(s.chunks_exact(channels).map(|f| (f[0], f[r])));
            } else {
                let l = floats(0);
                let r = if n > 1 { floats(1) } else { l };
                self.push(l.iter().zip(r).map(|(&a, &b)| (a, b)));
            }
        }
    }
}
