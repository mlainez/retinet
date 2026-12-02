// SPDX-License-Identifier: MIT
//! The capture side (PipeWire thread) and the encoder thread.
//!
//! The capture thread imports each frame, converts it into a free NV12 slot
//! and hands the slot to the encoder; only the newest waits, an older one
//! still waiting is dropped. Pointer metadata is forwarded to the iMac at
//! once, independent of the video. The encoder thread encodes, sends RTP,
//! re-encodes the last frame when the screen has been idle for 100 ms, and
//! makes an IDR when the iMac asks for one.

use crate::capture::Handler;
use crate::net::{CursorPacket, Rtp};
use crate::vaenc::{Converter, DmaBuf, H264, POOL};
use pipewire::spa::sys as spa_sys;
use std::net::{SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const IDLE_REPEAT: Duration = Duration::from_millis(100);
const CURSOR_MAX: usize = 64; // the receiver's GPU (DCE 6) has 64x64 hardware cursors
const CURSOR_RESEND: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Slots {
    pending: Option<(usize, Instant)>,
    last: Option<usize>, // being encoded, kept for idle repeats
}

pub struct Shared {
    slots: Mutex<Slots>,
    wake: Condvar,
    pub frames_in: AtomicU32,
    pub cursor_updates: AtomicU32,
    pub convert_us: AtomicU32,
}

impl Shared {
    pub fn new() -> Arc<Shared> {
        Arc::new(Shared {
            slots: Mutex::new(Slots::default()),
            wake: Condvar::new(),
            frames_in: AtomicU32::new(0),
            cursor_updates: AtomicU32::new(0),
            convert_us: AtomicU32::new(0),
        })
    }
}

// ----------------------------------------------------------------- capture

pub struct Capture {
    conv: Converter,
    shared: Arc<Shared>,
    width: u32,
    height: u32,
    cursor: Cursor,
}

impl Capture {
    pub fn new(conv: Converter, shared: Arc<Shared>, width: u32, height: u32, cursor_dst: SocketAddrV4) -> Capture {
        Capture { conv, shared, width, height, cursor: Cursor::new(cursor_dst) }
    }
}

impl Handler for Capture {
    fn format(&mut self, width: u32, height: u32, _alpha: bool) {
        if (width, height) != (self.width, self.height) {
            eprintln!("tdm-send: GNOME sends {width}x{height}, expected {}x{}", self.width, self.height);
        }
        self.conv.forget_imports();
    }

    fn frame(&mut self, buf: DmaBuf) {
        let t_in = Instant::now();
        self.shared.frames_in.fetch_add(1, Ordering::Relaxed);
        let src = match self.conv.import(buf) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tdm-send: {e}");
                return;
            }
        };
        let slot = {
            let s = self.shared.slots.lock().unwrap();
            (0..POOL).find(|&i| s.pending.map(|p| p.0) != Some(i) && s.last != Some(i)).unwrap()
        };
        if let Err(e) = self.conv.convert(src, slot) {
            eprintln!("tdm-send: {e}");
            return;
        }
        self.shared.convert_us.fetch_add(t_in.elapsed().as_micros() as u32, Ordering::Relaxed);
        self.shared.slots.lock().unwrap().pending = Some((slot, t_in));
        self.shared.wake.notify_one();
    }

    fn cursor(&mut self, meta: &spa_sys::spa_meta_cursor) {
        if self.cursor.update(meta) {
            self.shared.cursor_updates.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn buffers_changed(&mut self) {
        self.conv.forget_imports();
    }

    fn tick(&mut self) {
        self.cursor.resend();
    }
}

// ------------------------------------------------------------------ cursor

struct Cursor {
    sock: Option<UdpSocket>,
    dst: SocketAddrV4,
    x: i32,
    y: i32,
    visible: bool,
    w: usize,
    h: usize,
    hot_x: i32,
    hot_y: i32,
    pixels: Vec<u8>,
    sent: bool,
    /// The size of GNOME's last image, logged when it changes.
    source_size: (usize, usize),
    bitmap_sent: Instant,
    pkt: Vec<u8>,
}

impl Cursor {
    fn new(dst: SocketAddrV4) -> Cursor {
        Cursor {
            sock: UdpSocket::bind("0.0.0.0:0").ok(),
            dst,
            x: 0,
            y: 0,
            visible: false,
            w: 0,
            h: 0,
            hot_x: 0,
            hot_y: 0,
            pixels: vec![0; CURSOR_MAX * CURSOR_MAX * 4],
            source_size: (0, 0),
            sent: false,
            bitmap_sent: Instant::now(),
            pkt: Vec::new(),
        }
    }

    fn send(&mut self, with_bitmap: bool) {
        let bitmap = (with_bitmap && self.w > 0 && self.h > 0).then(|| &self.pixels[..self.w * self.h * 4]);
        CursorPacket {
            visible: self.visible,
            bitmap,
            w: self.w as u16,
            h: self.h as u16,
            hot_x: self.hot_x as i16,
            hot_y: self.hot_y as i16,
            x: self.x,
            y: self.y,
        }
        .encode(&mut self.pkt);
        if bitmap.is_some() {
            self.bitmap_sent = Instant::now();
        }
        if let Some(s) = &self.sock {
            let _ = s.send_to(&self.pkt, self.dst);
        }
        self.sent = true;
    }

    /// Re-sends the sprite now and then, for a receiver that started late or
    /// lost the packet.
    fn resend(&mut self) {
        if self.sent && self.bitmap_sent.elapsed() >= CURSOR_RESEND {
            self.send(true);
        }
    }

    /// Converts GNOME's sprite to ARGB8888 (premultiplied, as both sides
    /// use it): its transparent border trimmed, then shrunk smoothly only
    /// as much as the iMac's CURSOR_MAX hardware cursor needs. (GNOME draws
    /// a 68x68 sprite at scale 2 around a smaller arrow.)
    unsafe fn store_bitmap(&mut self, mc: &spa_sys::spa_meta_cursor, bm: *const spa_sys::spa_meta_bitmap) -> bool {
        let bm = &*bm;
        // byte index of R, G, B, A in a source pixel
        let (ri, gi, bi, ai) = match bm.format {
            spa_sys::SPA_VIDEO_FORMAT_RGBA => (0, 1, 2, 3),
            spa_sys::SPA_VIDEO_FORMAT_BGRA => (2, 1, 0, 3),
            spa_sys::SPA_VIDEO_FORMAT_ARGB => (1, 2, 3, 0),
            spa_sys::SPA_VIDEO_FORMAT_ABGR => (3, 2, 1, 0),
            _ => return false,
        };
        let (w, h) = (bm.size.width as usize, bm.size.height as usize);
        if (w, h) != self.source_size {
            eprintln!("tdm-send: pointer image {w}x{h} from GNOME, hotspot {},{}", mc.hotspot.x, mc.hotspot.y);
            self.source_size = (w, h);
        }
        let src = (bm as *const _ as *const u8).add(bm.offset as usize);
        let stride = bm.stride as usize;
        // B, G, R, A of a source pixel.
        let px = |x: usize, y: usize| -> [u8; 4] {
            let p = src.add(y * stride + x * 4);
            [*p.add(bi), *p.add(gi), *p.add(ri), *p.add(ai)]
        };
        let sprite = Sprite::from_fn(w, h, px).trimmed();
        let hot = (mc.hotspot.x - sprite.x0 as i32, mc.hotspot.y - sprite.y0 as i32);
        let fitted = sprite.fit(CURSOR_MAX);
        let k = fitted.w as f64 / sprite.w.max(1) as f64;
        self.w = fitted.w;
        self.h = fitted.h;
        self.hot_x = (hot.0 as f64 * k).round() as i32;
        self.hot_y = (hot.1 as f64 * k).round() as i32;
        self.pixels[..fitted.px.len()].copy_from_slice(&fitted.px);
        true
    }

    fn update(&mut self, mc: &spa_sys::spa_meta_cursor) -> bool {
        let valid = mc.id != 0;
        let mut new_bitmap = false;
        if valid && mc.bitmap_offset as usize >= std::mem::size_of::<spa_sys::spa_meta_cursor>() {
            unsafe {
                let bm = (mc as *const _ as *const u8).add(mc.bitmap_offset as usize) as *const spa_sys::spa_meta_bitmap;
                if (*bm).size.width == 0 || (*bm).size.height == 0 {
                    self.w = 0;
                    self.h = 0;
                } else {
                    new_bitmap = self.store_bitmap(mc, bm);
                }
            }
        }
        let visible = valid && self.w > 0 && self.h > 0;
        let (x, y) = if valid { (mc.position.x, mc.position.y) } else { (self.x, self.y) };
        if !new_bitmap && self.sent && visible == self.visible && (x, y) == (self.x, self.y) {
            return false;
        }
        self.visible = visible;
        self.x = x;
        self.y = y;
        self.send(new_bitmap);
        true
    }
}

// ----------------------------------------------------------------- encoder

pub struct EncoderThread {
    /// One encoder and one RTP stream per side-by-side picture.
    pub enc: Vec<H264>,
    pub shared: Arc<Shared>,
    pub rtp: Vec<Rtp>,
    pub keys: UdpSocket,
    pub quit: &'static AtomicBool,
    pub stats: bool,
    /// Zero of the RTP clock, shared with the time server.
    pub epoch: Instant,
}

impl EncoderThread {
    pub fn run(mut self) {
        let mut last_send = Instant::now();
        let mut force_key = false;
        let mut st = Stats::new();
        let _ = self.keys.set_nonblocking(true);
        while !self.quit.load(Ordering::Relaxed) {
            let job = {
                let mut s = self.shared.slots.lock().unwrap();
                if s.pending.is_none() {
                    s = self.shared.wake.wait_timeout(s, Duration::from_millis(20)).unwrap().0;
                }
                let job = s.pending.take();
                if let Some((slot, _)) = job {
                    s.last = Some(slot);
                }
                (job, s.last)
            };
            let mut buf = [0u8; 64];
            while let Ok(n) = self.keys.recv(&mut buf) {
                if buf[..n].starts_with(b"TDM-KEY") {
                    force_key = true;
                }
            }
            let (slot, t_in) = match job {
                (Some((slot, t_in)), _) => (slot, t_in),
                (None, Some(last)) if force_key || last_send.elapsed() >= IDLE_REPEAT => (last, Instant::now()),
                _ => {
                    st.maybe_print(self.stats, &self.shared);
                    continue;
                }
            };
            let t0 = Instant::now();
            // The parts of a frame encode at once, each on its own context.
            let aus: Vec<Result<Vec<u8>, String>> = std::thread::scope(|s| {
                let (first, rest) = self.enc.split_first_mut().unwrap();
                let others: Vec<_> = rest.iter_mut().map(|e| s.spawn(move || e.encode(slot, force_key))).collect();
                let mut aus = vec![first.encode(slot, force_key)];
                aus.extend(others.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("encoder panicked".into()))));
                aus
            });
            // RTP time is the capture time, so the receiver can measure
            // end-to-end latency (see net::time_server); every part of a
            // frame carries the same.
            let ts = ((t_in - self.epoch).as_micros() as u64 * 9 / 100) as u32;
            let mut bytes = 0;
            for (k, au) in aus.into_iter().enumerate() {
                match au {
                    Ok(au) => {
                        self.rtp[k].access_unit(&au, ts);
                        bytes += au.len();
                    }
                    Err(e) => eprintln!("tdm-send: {e}"),
                }
            }
            st.frame(bytes, t0.elapsed(), t_in.elapsed());
            force_key = false;
            last_send = Instant::now();
            st.maybe_print(self.stats, &self.shared);
        }
    }
}

struct Stats {
    t0: Instant,
    frames: u32,
    bytes: usize,
    encode: Duration,
    latency: Duration,
}

impl Stats {
    fn new() -> Stats {
        Stats { t0: Instant::now(), frames: 0, bytes: 0, encode: Duration::ZERO, latency: Duration::ZERO }
    }

    fn frame(&mut self, bytes: usize, encode: Duration, latency: Duration) {
        self.frames += 1;
        self.bytes += bytes;
        self.encode += encode;
        self.latency += latency;
    }

    fn maybe_print(&mut self, enabled: bool, shared: &Shared) {
        let secs = self.t0.elapsed().as_secs_f64();
        if secs < 5.0 {
            return;
        }
        let fin = shared.frames_in.swap(0, Ordering::Relaxed);
        let cursor = shared.cursor_updates.swap(0, Ordering::Relaxed);
        let conv = shared.convert_us.swap(0, Ordering::Relaxed);
        if enabled {
            let n = self.frames.max(1) as f64;
            eprintln!(
                "stats: {:.1} fps from GNOME, {:.1} fps sent, capture-to-send {:.1} ms \
                 (convert {:.1}, encode {:.1}), {:.0} KB/frame, {:.1} cursor updates/s",
                fin as f64 / secs,
                self.frames as f64 / secs,
                self.latency.as_secs_f64() * 1e3 / n,
                conv as f64 / 1e3 / fin.max(1) as f64,
                self.encode.as_secs_f64() * 1e3 / n,
                self.bytes as f64 / 1024.0 / n,
                cursor as f64 / secs
            );
        }
        *self = Stats::new();
    }
}

/// A cursor image: B, G, R, A bytes per pixel, premultiplied.
struct Sprite {
    w: usize,
    h: usize,
    px: Vec<u8>,
    /// Where it starts in the image it was trimmed from.
    x0: usize,
    y0: usize,
}

impl Sprite {
    fn from_fn(w: usize, h: usize, f: impl Fn(usize, usize) -> [u8; 4]) -> Sprite {
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                px.extend_from_slice(&f(x, y));
            }
        }
        Sprite { w, h, px, x0: 0, y0: 0 }
    }

    fn at(&self, x: usize, y: usize) -> &[u8] {
        &self.px[(y * self.w + x) * 4..][..4]
    }

    /// Without its fully transparent border.
    fn trimmed(self) -> Sprite {
        let opaque = |x: usize, y: usize| self.at(x, y)[3] != 0;
        let rows: Vec<usize> = (0..self.h).filter(|&y| (0..self.w).any(|x| opaque(x, y))).collect();
        let cols: Vec<usize> = (0..self.w).filter(|&x| (0..self.h).any(|y| opaque(x, y))).collect();
        let (Some(&y0), Some(&y1), Some(&x0), Some(&x1)) = (rows.first(), rows.last(), cols.first(), cols.last()) else {
            return self;
        };
        let t = Sprite::from_fn(x1 - x0 + 1, y1 - y0 + 1, |x, y| {
            let p = self.at(x0 + x, y0 + y);
            [p[0], p[1], p[2], p[3]]
        });
        Sprite { x0: self.x0 + x0, y0: self.y0 + y0, ..t }
    }

    /// Shrunk (area average) to fit `max` x `max`; as is if it does.
    fn fit(&self, max: usize) -> Sprite {
        if self.w <= max && self.h <= max {
            return Sprite { w: self.w, h: self.h, px: self.px.clone(), x0: self.x0, y0: self.y0 };
        }
        let k = (max as f64 / self.w as f64).min(max as f64 / self.h as f64);
        let (w, h) = (((self.w as f64 * k).round() as usize).max(1), ((self.h as f64 * k).round() as usize).max(1));
        let out = Sprite::from_fn(w, h, |x, y| {
            // The source pixels this one covers.
            let (sx0, sx1) = (x as f64 / k, (x + 1) as f64 / k);
            let (sy0, sy1) = (y as f64 / k, (y + 1) as f64 / k);
            let mut sum = [0f64; 4];
            let mut area = 0.0;
            let mut sy = sy0.floor() as usize;
            while (sy as f64) < sy1 && sy < self.h {
                let wy = (sy1.min(sy as f64 + 1.0) - sy0.max(sy as f64)).max(0.0);
                let mut sx = sx0.floor() as usize;
                while (sx as f64) < sx1 && sx < self.w {
                    let wx = (sx1.min(sx as f64 + 1.0) - sx0.max(sx as f64)).max(0.0);
                    let p = self.at(sx, sy);
                    for i in 0..4 {
                        sum[i] += p[i] as f64 * wx * wy;
                    }
                    area += wx * wy;
                    sx += 1;
                }
                sy += 1;
            }
            sum.map(|v| (v / area.max(1e-9)).round().min(255.0) as u8)
        });
        Sprite { x0: self.x0, y0: self.y0, ..out }
    }
}

#[cfg(test)]
mod tests {
    use super::Sprite;

    #[test]
    fn a_padded_sprite_keeps_its_size() {
        // 68x68 with a 52x52 opaque square at (8, 8), as GNOME at scale 2.
        let s = Sprite::from_fn(68, 68, |x, y| if (8..60).contains(&x) && (8..60).contains(&y) { [255; 4] } else { [0; 4] });
        let t = s.trimmed();
        assert_eq!((t.w, t.h, t.x0, t.y0), (52, 52, 8, 8));
        let f = t.fit(64);
        assert_eq!((f.w, f.h), (52, 52));
    }

    #[test]
    fn a_large_sprite_shrinks_smoothly_to_fit() {
        let s = Sprite::from_fn(96, 80, |_, _| [200, 100, 50, 255]);
        let f = s.trimmed().fit(64);
        assert_eq!((f.w, f.h), (64, 53));
        assert!(f.px.chunks(4).all(|p| p == [200, 100, 50, 255]));
    }
}
