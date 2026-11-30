// SPDX-License-Identifier: MIT
//! RTP depacketization (RFC 6184 for H.264, RFC 7798 for HEVC) into
//! Annex B access units.
//!
//! An access unit ends with the RTP marker bit. A sequence gap, or a new
//! timestamp before the marker, marks the unit broken: the decoder would
//! only spread the damage, so the caller drops units until the next IDR and
//! asks the sender for one.

use std::time::Instant;

pub struct AccessUnit {
    pub data: Vec<u8>,
    pub idr: bool,
    pub broken: bool,
    /// Arrival of the unit's first packet.
    pub arrival: Instant,
    /// RTP timestamp: the capture time on the sender's 90 kHz clock.
    pub ts: u32,
}

pub struct Depacketizer {
    hevc: bool,
    data: Vec<u8>,
    ts: Option<u32>,
    idr: bool,
    broken: bool,
    arrival: Instant,
    last_seq: Option<u16>,
    pub lost: u32,
}

impl Depacketizer {
    pub fn new(hevc: bool) -> Depacketizer {
        Depacketizer {
            hevc,
            data: Vec::with_capacity(1 << 20),
            ts: None,
            idr: false,
            broken: false,
            arrival: Instant::now(),
            last_seq: None,
            lost: 0,
        }
    }

    fn nal_is_idr(&self, header: u8) -> bool {
        if self.hevc {
            matches!((header >> 1) & 0x3f, 19..=21 | 32..=34)
        } else {
            matches!(header & 0x1f, 5 | 7 | 8)
        }
    }

    fn start_nal(&mut self, header: &[u8]) {
        self.idr |= self.nal_is_idr(header[0]);
        self.data.extend_from_slice(&[0, 0, 0, 1]);
        self.data.extend_from_slice(header);
    }

    fn take(&mut self) -> AccessUnit {
        let au = AccessUnit {
            data: std::mem::replace(&mut self.data, Vec::with_capacity(1 << 20)),
            idr: self.idr,
            broken: self.broken,
            arrival: self.arrival,
            ts: self.ts.unwrap_or(0),
        };
        self.ts = None;
        self.idr = false;
        self.broken = false;
        au
    }

    /// Adds one RTP packet; completed access units are appended to `out`
    /// (a unit cut short by a new timestamp comes out broken).
    pub fn push(&mut self, pkt: &[u8], now: Instant, out: &mut Vec<AccessUnit>) {
        if pkt.len() < 12 || pkt[0] >> 6 != 2 {
            return;
        }
        let cc = (pkt[0] & 0x0f) as usize;
        let marker = pkt[1] & 0x80 != 0;
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        let ts = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
        let mut off = 12 + 4 * cc;
        if pkt[0] & 0x10 != 0 {
            if pkt.len() < off + 4 {
                return;
            }
            off += 4 + 4 * u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        }
        let mut end = pkt.len();
        if pkt[0] & 0x20 != 0 {
            end = end.saturating_sub(*pkt.last().unwrap() as usize);
        }
        if off >= end {
            return;
        }
        let payload = &pkt[off..end];

        if let Some(last) = self.last_seq {
            let gap = seq.wrapping_sub(last).wrapping_sub(1);
            if gap != 0 && gap < 0x8000 {
                self.lost += gap as u32;
                self.broken = true;
            }
        }
        self.last_seq = Some(seq);
        if self.ts.is_some_and(|t| t != ts) {
            self.broken = true;
            out.push(self.take());
        }
        if self.ts.is_none() {
            self.ts = Some(ts);
            self.arrival = now;
        }
        if self.hevc {
            self.push_hevc(payload);
        } else {
            self.push_h264(payload);
        }
        if marker {
            out.push(self.take());
        }
    }

    fn push_h264(&mut self, p: &[u8]) {
        match p[0] & 0x1f {
            1..=23 => {
                self.start_nal(&p[..1]);
                self.data.extend_from_slice(&p[1..]);
            }
            24 => {
                // STAP-A: 16-bit size, NAL, ...
                let mut i = 1;
                while i + 2 <= p.len() {
                    let n = u16::from_be_bytes([p[i], p[i + 1]]) as usize;
                    i += 2;
                    if n == 0 || i + n > p.len() {
                        self.broken = true;
                        break;
                    }
                    self.start_nal(&p[i..i + 1]);
                    self.data.extend_from_slice(&p[i + 1..i + n]);
                    i += n;
                }
            }
            28 if p.len() > 2 => {
                if p[1] & 0x80 != 0 {
                    self.start_nal(&[(p[0] & 0xe0) | (p[1] & 0x1f)]);
                }
                self.data.extend_from_slice(&p[2..]);
            }
            _ => self.broken = true,
        }
    }

    fn push_hevc(&mut self, p: &[u8]) {
        if p.len() < 3 {
            self.broken = true;
            return;
        }
        match (p[0] >> 1) & 0x3f {
            49 => {
                // FU: 2-byte payload header, FU header, data
                if p[2] & 0x80 != 0 {
                    let t = p[2] & 0x3f;
                    self.start_nal(&[(p[0] & 0x81) | (t << 1), p[1]]);
                }
                self.data.extend_from_slice(&p[3..]);
            }
            48 => {
                // AP: 16-bit size, NAL, ...
                let mut i = 2;
                while i + 2 <= p.len() {
                    let n = u16::from_be_bytes([p[i], p[i + 1]]) as usize;
                    i += 2;
                    if n < 2 || i + n > p.len() {
                        self.broken = true;
                        break;
                    }
                    self.start_nal(&p[i..i + 2]);
                    self.data.extend_from_slice(&p[i + 2..i + n]);
                    i += n;
                }
            }
            _ => {
                self.start_nal(&p[..2]);
                self.data.extend_from_slice(&p[2..]);
            }
        }
    }
}
