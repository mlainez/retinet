// SPDX-License-Identifier: MIT
//! The sender's clock, seen from here, for end-to-end latency.
//!
//! Twice a second "TDM-PING" + our time goes to the sender's PORT-5; it
//! answers "TDM-PONG" + our time + its time. With t1 sent, t3 received
//! and s the sender's time, the offset is s - (t1 + t3) / 2, assuming a
//! symmetric path; of recent samples, the one with the shortest round trip
//! is kept (the least queueing, so the most accurate). The sender's RTP
//! timestamps are capture times on its clock (90 kHz), which the offset
//! turns into times on ours.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

pub struct Clock {
    epoch: Instant,
    offset_us: AtomicI64, // sender time - our time
    rtt_us: AtomicI64,
    synced: AtomicBool,
}

impl Clock {
    pub fn new() -> Clock {
        Clock { epoch: Instant::now(), offset_us: AtomicI64::new(0), rtt_us: AtomicI64::new(0), synced: AtomicBool::new(false) }
    }

    /// Microseconds on our clock.
    pub fn us(&self, t: Instant) -> i64 {
        t.saturating_duration_since(self.epoch).as_micros() as i64
    }

    pub fn rtt_ms(&self) -> f64 {
        self.rtt_us.load(Ordering::Relaxed) as f64 / 1e3
    }

    /// When the frame with RTP timestamp `ts` was captured, on our clock.
    pub fn capture_us(&self, ts: u32) -> Option<i64> {
        if !self.synced.load(Ordering::Relaxed) {
            return None;
        }
        let offset = self.offset_us.load(Ordering::Relaxed);
        let sender_now = self.us(Instant::now()) + offset;
        // 32-bit 90 kHz wraps every 13.25 h: take the wrap nearest to now.
        let period = (1i64 << 32) * 100 / 9;
        let ts_us = ts as i64 * 100 / 9;
        let k = ((sender_now - ts_us) as f64 / period as f64).round() as i64;
        Some(ts_us + k * period - offset)
    }

    pub fn run(&self, sender: SocketAddr, quit: &AtomicBool) {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { return };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        let mut samples: Vec<(i64, i64)> = Vec::new(); // (rtt, offset)
        let mut last_ping = None::<Instant>;
        let mut buf = [0u8; 64];
        while !quit.load(Ordering::Relaxed) {
            if last_ping.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                let mut ping = [0u8; 16];
                ping[..8].copy_from_slice(b"TDM-PING");
                ping[8..].copy_from_slice(&self.us(Instant::now()).to_le_bytes());
                let _ = sock.send_to(&ping, sender);
                last_ping = Some(Instant::now());
            }
            let Ok(n) = sock.recv(&mut buf) else { continue };
            let t3 = self.us(Instant::now());
            if n != 24 || &buf[..8] != b"TDM-PONG" {
                continue;
            }
            let t1 = i64::from_le_bytes(buf[8..16].try_into().unwrap());
            let s = u64::from_le_bytes(buf[16..24].try_into().unwrap()) as i64;
            samples.push((t3 - t1, s - (t1 + t3) / 2));
            if samples.len() > 20 {
                samples.remove(0);
            }
            let &(rtt, offset) = samples.iter().min_by_key(|s| s.0).unwrap();
            self.rtt_us.store(rtt, Ordering::Relaxed);
            self.offset_us.store(offset, Ordering::Relaxed);
            self.synced.store(true, Ordering::Relaxed);
        }
    }
}
