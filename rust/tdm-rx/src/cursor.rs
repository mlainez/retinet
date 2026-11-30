// SPDX-License-Identifier: MIT
//! The pointer on the GPU's hardware cursor plane, from "TDMC" packets
//! (UDP PORT-3), on its own thread: a packet is applied as soon as it
//! arrives, independent of the video.
//!
//! Packet: "TDMC", u8 visible, u8 has_bitmap, u16 w, u16 h, i16 hot_x,
//! i16 hot_y, i32 x, i32 y (little-endian, hotspot position in stream
//! pixels), then w*h premultiplied ARGB8888 pixels when has_bitmap is set.

// Legacy cursor ioctls on purpose: the display uses legacy KMS throughout,
// and amdgpu applies legacy cursor moves at once, without waiting for a flip.
#![allow(deprecated)]

use crate::display::Card;
use drm::control::{crtc, Device as ControlDevice};
use drm::Device as DrmDevice;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const HDR: usize = 22;

pub struct CursorThread {
    pub card: Arc<Card>,
    pub crtc: crtc::Handle,
    pub mode: (u16, u16),
    pub stream: (u32, u32),
    pub port: u16,
    pub mode_set: Arc<AtomicBool>,
    pub quit: &'static AtomicBool,
}

impl CursorThread {
    pub fn run(self) -> Result<(), String> {
        let sock = UdpSocket::bind(("0.0.0.0", self.port)).map_err(|e| format!("UDP {}: {e}", self.port))?;
        sock.set_read_timeout(Some(Duration::from_millis(200))).ok();
        let gbm = gbm::Device::new(self.card.0.try_clone().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let cap = |c| self.card.get_driver_capability(c).unwrap_or(64).clamp(16, 256) as u32;
        let (cw, ch) = (cap(drm::DriverCapability::CursorWidth), cap(drm::DriverCapability::CursorHeight));
        let mut bos = Vec::new();
        for _ in 0..2 {
            bos.push(
                gbm.create_buffer_object::<()>(
                    cw,
                    ch,
                    gbm::Format::Argb8888,
                    gbm::BufferObjectFlags::CURSOR | gbm::BufferObjectFlags::WRITE,
                )
                .map_err(|e| format!("cursor buffer: {e}"))?,
            );
        }
        eprintln!("tdm-rx: hardware cursor {cw}x{ch} on UDP {}", self.port);
        let (cw, ch) = (cw as usize, ch as usize);
        let mut img = vec![0u8; cw * ch * 4];
        let mut buf = vec![0u8; 65536];
        let (mut cur, mut hot, mut has_image, mut shown) = (0usize, (0i32, 0i32), false, false);
        let hide = |card: &Card| card.set_cursor2::<gbm::BufferObject<()>>(self.crtc, None, (0, 0));

        while !self.quit.load(Ordering::Relaxed) {
            let Ok(n) = sock.recv(&mut buf) else { continue };
            if n < HDR || &buf[..4] != b"TDMC" || !self.mode_set.load(Ordering::Acquire) {
                continue;
            }
            let visible = buf[4] != 0;
            let has_bitmap = buf[5] != 0;
            let w = u16::from_le_bytes([buf[6], buf[7]]) as usize;
            let h = u16::from_le_bytes([buf[8], buf[9]]) as usize;
            let hx = i16::from_le_bytes([buf[10], buf[11]]) as i32;
            let hy = i16::from_le_bytes([buf[12], buf[13]]) as i32;
            let x = i32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]);
            let y = i32::from_le_bytes([buf[18], buf[19], buf[20], buf[21]]);
            if has_bitmap && w <= cw && h <= ch && n >= HDR + w * h * 4 {
                img.fill(0);
                for row in 0..h {
                    img[row * cw * 4..][..w * 4].copy_from_slice(&buf[HDR + row * w * 4..][..w * 4]);
                }
                let next = 1 - cur;
                if bos[next].write(&img).is_ok()
                    && self.card.set_cursor2(self.crtc, Some(&bos[next]), (hx, hy)).is_ok()
                {
                    cur = next;
                    hot = (hx, hy);
                    has_image = true;
                    shown = true;
                }
            }
            if !has_image {
                continue;
            }
            if !visible {
                if shown {
                    let _ = hide(&self.card);
                    shown = false;
                }
                continue;
            }
            if !shown {
                let _ = self.card.set_cursor2(self.crtc, Some(&bos[cur]), hot);
                shown = true;
            }
            let px = (x as i64 * self.mode.0 as i64 / self.stream.0 as i64) as i32 - hot.0;
            let py = (y as i64 * self.mode.1 as i64 / self.stream.1 as i64) as i32 - hot.1;
            let _ = self.card.move_cursor(self.crtc, (px, py));
        }
        let _ = hide(&self.card);
        Ok(())
    }
}
