// SPDX-License-Identifier: MIT
//! The heartbeat from tdm-send, the beacon to it, the iMac's address and
//! the AirPlay video socket.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;

pub const HEARTBEAT_PORT: u16 = 4999;
const BEACON_PORT: u16 = 4996;
pub const AIRPLAY_PORT: u16 = 5200;

/// The iMac's IPv4 address: eth0's, else any other non-loopback one.
pub fn current_ip() -> Option<Ipv4Addr> {
    let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list freed below; entries are only read.
    unsafe {
        if libc::getifaddrs(&mut ifa) != 0 {
            return None;
        }
        let mut found = None;
        for pass in 0..2 {
            let mut i = ifa;
            while !i.is_null() && found.is_none() {
                let e = &*i;
                i = e.ifa_next;
                if e.ifa_addr.is_null() || (*e.ifa_addr).sa_family as i32 != libc::AF_INET {
                    continue;
                }
                if e.ifa_flags & libc::IFF_LOOPBACK as u32 != 0 {
                    continue;
                }
                if pass == 0 && std::ffi::CStr::from_ptr(e.ifa_name).to_bytes() != b"eth0" {
                    continue;
                }
                let sin = &*(e.ifa_addr as *const libc::sockaddr_in);
                found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            }
            if found.is_some() {
                break;
            }
        }
        libc::freeifaddrs(ifa);
        found
    }
}

/// The iMac's IPv4 links that broadcast: name, address and broadcast
/// address. A Thunderbolt cable to a computer is a link of its own
/// (thunderbolt0, thunderbolt1).
fn links() -> Vec<(String, Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list freed below; entries are only read.
    unsafe {
        if libc::getifaddrs(&mut ifa) != 0 {
            return out;
        }
        let mut i = ifa;
        while !i.is_null() {
            let e = &*i;
            i = e.ifa_next;
            let flags = e.ifa_flags;
            if e.ifa_addr.is_null()
                || (*e.ifa_addr).sa_family as i32 != libc::AF_INET
                || flags & libc::IFF_LOOPBACK as u32 != 0
                || flags & libc::IFF_UP as u32 == 0
                || flags & libc::IFF_BROADCAST as u32 == 0
                || e.ifa_netmask.is_null()
            {
                continue;
            }
            let ip = |a: *mut libc::sockaddr| u32::from_be((*(a as *const libc::sockaddr_in)).sin_addr.s_addr);
            let (addr, mask) = (ip(e.ifa_addr), ip(e.ifa_netmask));
            let name = std::ffi::CStr::from_ptr(e.ifa_name).to_string_lossy().into_owned();
            // From the netmask: BusyBox ip adds addresses without one.
            out.push((name, Ipv4Addr::from(addr), Ipv4Addr::from(addr | !mask)));
        }
        libc::freeifaddrs(ifa);
    }
    out
}

/// Stream settings from the last heartbeat:
/// "TDM1 <w>x<h>@<fps> <codec> <tiles>[ b=<percent>][ v=1]".
#[derive(Clone, Default)]
pub struct Heartbeat {
    pub sender: Option<Ipv4Addr>,
    pub w: u32,
    pub h: u32,
    pub codec: String,
    pub tiles: u32,
    pub bright: Option<i32>,
    /// Page flips wait for the panel's refresh: no tearing, about 10 ms later.
    pub vsync: bool,
}

impl Heartbeat {
    fn parse(&mut self, msg: &str) {
        let mut f = msg.split_whitespace().skip(1);
        let size = f.next().unwrap_or("");
        if let Some((wh, _fps)) = size.split_once('@') {
            if let Some((w, h)) = wh.split_once('x') {
                if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                    (self.w, self.h) = (w, h);
                }
            }
        }
        if let Some(c) = f.next() {
            self.codec = c.chars().take(15).collect();
        }
        self.tiles = f.next().and_then(|t| t.parse().ok()).unwrap_or(4);
        self.bright = msg.split_whitespace().find_map(|w| w.strip_prefix("b=")).and_then(|b| b.parse().ok());
        self.vsync = msg.split_whitespace().any(|w| w == "v=1");
    }
}

pub struct Net {
    sock: UdpSocket,
}

impl Net {
    pub fn new() -> std::io::Result<Net> {
        let sock = UdpSocket::bind(("0.0.0.0", HEARTBEAT_PORT))?;
        sock.set_nonblocking(true)?;
        sock.set_broadcast(true)?;
        Ok(Net { sock })
    }

    pub fn fd(&self) -> i32 {
        self.sock.as_raw_fd()
    }

    /// Reads every waiting datagram; true when at least one was a heartbeat.
    pub fn drain(&self, hb: &mut Heartbeat) -> bool {
        let mut buf = [0u8; 128];
        let mut seen = false;
        while let Ok((n, from)) = self.sock.recv_from(&mut buf) {
            if n < 4 || &buf[..4] != b"TDM1" {
                continue;
            }
            let SocketAddr::V4(from) = from else { continue };
            seen = true;
            hb.sender = Some(*from.ip());
            hb.parse(&String::from_utf8_lossy(&buf[..n]));
        }
        seen
    }

    /// "TDM-HERE <ip> <w>x<h>[ tb]" on each link, with the iMac's address
    /// on that link: senders find the iMac with it, learn the panel's size
    /// in pixels to offer its full resolution, and prefer a Thunderbolt
    /// link ("tb") to the LAN.
    pub fn beacon(&self, panel: Option<(i32, i32)>) {
        for (name, ip, broadcast) in links() {
            let mut msg = format!("TDM-HERE {ip}");
            if let Some((w, h)) = panel {
                msg += &format!(" {w}x{h}");
            }
            if name.starts_with("thunderbolt") {
                msg += " tb";
            }
            let _ = self.sock.send_to(msg.as_bytes(), (broadcast, BEACON_PORT));
        }
    }
}

/// 127.0.0.1:5200, bound before any mirroring so the first keyframe waits
/// in its 16 MB buffer for the tdm-rx that tdm then starts on it.
pub fn airplay_socket() -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, AIRPLAY_PORT))?;
    let size: libc::c_int = 16 << 20;
    // SAFETY: a plain socket option on a socket owned here.
    unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUFFORCE,
            &size as *const _ as *const libc::c_void,
            std::mem::size_of_val(&size) as libc::socklen_t,
        );
    }
    s.set_nonblocking(true)?;
    Ok(s)
}

/// Discards what reached the AirPlay socket outside a mirroring session.
pub fn drain(s: &UdpSocket) {
    let mut buf = [0u8; 2048];
    while s.recv(&mut buf).is_ok() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_fields() {
        let mut hb = Heartbeat::default();
        hb.parse("TDM1 3840x2160@60 h264 1 b=42");
        assert_eq!((hb.w, hb.h, hb.codec.as_str(), hb.tiles, hb.bright), (3840, 2160, "h264", 1, Some(42)));
        assert!(!hb.vsync);
        hb.parse("TDM1 3840x2160@60 h264 1 b=42 v=1");
        assert!(hb.vsync);
        hb.parse("TDM1 3840x2160@60 h264 1");
        assert_eq!((hb.bright, hb.vsync), (None, false));
        hb.parse("TDM1 5120x2880@60 hevc");
        assert_eq!((hb.w, hb.tiles), (5120, 4));
    }
}
