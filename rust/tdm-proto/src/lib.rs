// SPDX-License-Identifier: MIT
//! Everything a sender (tdm-send on Linux or macOS) says to the iMac, and
//! how it finds it.
//!
//!   UDP PORT      RTP H.264 (RFC 6184, payload type 96, FU-A above the MTU)
//!   UDP PORT-1    heartbeat "TDM1 WxH@FPS h264 1[ b=PERCENT][ v=1]", 4 per second
//!   UDP PORT-2    keyframe requests "TDM-KEY" from the iMac (received here)
//!   UDP PORT-3    cursor packets "TDMC" (see CursorPacket)
//!   UDP PORT-5    clock probes from the iMac (see time_server)
//!   UDP 4996      the iMac's beacon "TDM-HERE <ip>", broadcast every second,
//!                 followed by "TDM-PANEL <ip> <w>x<h>" (its panel's pixels)

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

pub const BEACON_PORT: u16 = 4996;
const RTP_MTU: usize = 1400;

pub struct Rtp {
    sock: UdpSocket,
    dst: SocketAddrV4,
    seq: u16,
    ssrc: u32,
    pkt: Vec<u8>,
}

impl Rtp {
    pub fn new(dst: SocketAddrV4) -> std::io::Result<Rtp> {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        // Room for a whole keyframe in the socket buffer.
        let size: libc::c_int = 8 << 20;
        unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&sock),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &size as *const _ as *const libc::c_void,
                std::mem::size_of_val(&size) as u32,
            );
        }
        let ssrc = std::process::id() ^ (Instant::now().elapsed().subsec_nanos());
        Ok(Rtp { sock, dst, seq: 0, ssrc, pkt: Vec::with_capacity(RTP_MTU + 32) })
    }

    fn send(&mut self, hdr: &[u8], payload: &[u8], ts: u32, marker: bool) {
        self.pkt.clear();
        self.pkt.extend_from_slice(&[0x80, (marker as u8) << 7 | 96]);
        self.pkt.extend_from_slice(&self.seq.to_be_bytes());
        self.pkt.extend_from_slice(&ts.to_be_bytes());
        self.pkt.extend_from_slice(&self.ssrc.to_be_bytes());
        self.pkt.extend_from_slice(hdr);
        self.pkt.extend_from_slice(payload);
        self.seq = self.seq.wrapping_add(1);
        let _ = self.sock.send_to(&self.pkt, self.dst);
    }

    /// One NAL unit: a single packet if it fits, otherwise FU-A fragments.
    fn nal(&mut self, nal: &[u8], ts: u32, last: bool) {
        if nal.len() <= RTP_MTU - 12 {
            self.send(&[], nal, ts, last);
            return;
        }
        let room = RTP_MTU - 12 - 2;
        let mut rest = &nal[1..];
        let mut first = true;
        while !rest.is_empty() {
            let n = rest.len().min(room);
            let end = n == rest.len();
            let hdr = [(nal[0] & 0xe0) | 28, (first as u8) << 7 | (end as u8) << 6 | (nal[0] & 0x1f)];
            self.send(&hdr, &rest[..n], ts, last && end);
            rest = &rest[n..];
            first = false;
        }
    }

    /// Sends an Annex B access unit; `ts` is the 90 kHz RTP timestamp.
    /// Sends an access unit given as separate NAL units (no start codes),
    /// the marker on the last.
    pub fn nal_units(&mut self, nals: &[&[u8]], ts: u32) {
        let count = nals.len();
        for (k, nal) in nals.iter().enumerate() {
            self.nal(nal, ts, k + 1 == count);
        }
    }

    /// Sends an access unit in Annex B form (NAL units after start codes).
    pub fn access_unit(&mut self, au: &[u8], ts: u32) {
        let mut nals = Vec::new();
        let mut i = 0;
        let mut start = None;
        while i + 3 <= au.len() {
            if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
                if let Some(s) = start {
                    let mut e = i;
                    while e > s && au[e - 1] == 0 {
                        e -= 1;
                    }
                    nals.push((s, e));
                }
                i += 3;
                start = Some(i);
            } else {
                i += 1;
            }
        }
        if let Some(s) = start {
            nals.push((s, au.len()));
        }
        let count = nals.len();
        for (k, (s, e)) in nals.into_iter().enumerate() {
            self.nal(&au[s..e], ts, k + 1 == count);
        }
    }
}

/// The pointer, for the iMac's hardware cursor: little-endian header,
/// followed by w*h premultiplied ARGB8888 pixels when has_bitmap is set.
/// x, y is the hotspot position in stream pixels.
pub struct CursorPacket<'a> {
    pub visible: bool,
    pub bitmap: Option<&'a [u8]>,
    pub w: u16,
    pub h: u16,
    pub hot_x: i16,
    pub hot_y: i16,
    pub x: i32,
    pub y: i32,
}

impl CursorPacket<'_> {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(b"TDMC");
        out.push(self.visible as u8);
        out.push(self.bitmap.is_some() as u8);
        out.extend_from_slice(&self.w.to_le_bytes());
        out.extend_from_slice(&self.h.to_le_bytes());
        out.extend_from_slice(&self.hot_x.to_le_bytes());
        out.extend_from_slice(&self.hot_y.to_le_bytes());
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
        if let Some(b) = self.bitmap {
            out.extend_from_slice(b);
        }
    }
}

/// The iMac's beacon, heard on UDP 4996.
pub struct Beacon {
    sock: UdpSocket,
    last_seen: Option<(Ipv4Addr, Instant)>,
    /// The last "TDM-PANEL": address and panel pixels.
    panel: Option<(Ipv4Addr, (u32, u32))>,
}

enum BeaconMsg {
    Here(Ipv4Addr),
    Panel(Ipv4Addr, (u32, u32)),
}

fn parse_beacon(text: &str) -> Option<BeaconMsg> {
    if let Some(ip) = text.strip_prefix("TDM-HERE ") {
        return ip.trim().parse().ok().map(BeaconMsg::Here);
    }
    let mut f = text.strip_prefix("TDM-PANEL ")?.split_whitespace();
    let ip = f.next()?.parse().ok()?;
    let (w, h) = f.next()?.split_once('x')?;
    Some(BeaconMsg::Panel(ip, (w.parse().ok()?, h.parse().ok()?)))
}

impl Beacon {
    pub fn new() -> std::io::Result<Beacon> {
        // SO_REUSEADDR before bind (std cannot), so other listeners on the
        // port, e.g. another sender, do not block this one.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let sock = <UdpSocket as std::os::fd::FromRawFd>::from_raw_fd(fd);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let on: libc::c_int = 1;
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &on as *const _ as *const _, 4);
            // macOS also needs SO_REUSEPORT for a second listener on the port.
            #[cfg(target_os = "macos")]
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, &on as *const _ as *const _, 4);
            // Zeroed first: the BSDs have an extra length field.
            let mut addr: libc::sockaddr_in = std::mem::zeroed();
            addr.sin_family = libc::AF_INET as libc::sa_family_t;
            addr.sin_port = BEACON_PORT.to_be();
            if libc::bind(fd, &addr as *const _ as *const libc::sockaddr, std::mem::size_of_val(&addr) as u32) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Beacon { sock, last_seen: None, panel: None })
        }
    }

    /// Reads one message: Some(ip) for "TDM-HERE"; a "TDM-PANEL" is
    /// recorded and gives None.
    fn read(&mut self, timeout: Option<Duration>) -> Option<Ipv4Addr> {
        self.sock.set_read_timeout(timeout).ok()?;
        let mut buf = [0u8; 128];
        let (n, _) = self.sock.recv_from(&mut buf).ok()?;
        match parse_beacon(std::str::from_utf8(&buf[..n]).ok()?)? {
            BeaconMsg::Here(ip) => {
                self.last_seen = Some((ip, Instant::now()));
                Some(ip)
            }
            BeaconMsg::Panel(ip, size) => {
                self.panel = Some((ip, size));
                None
            }
        }
    }

    /// The panel size `ip` announces, waiting up to `timeout` for it; None
    /// from an iMac that does not announce it (images before 0.3).
    pub fn panel(&mut self, ip: Ipv4Addr, timeout: Duration) -> Option<(u32, u32)> {
        let t0 = Instant::now();
        loop {
            if let Some((seen, size)) = self.panel {
                if seen == ip {
                    return Some(size);
                }
            }
            let left = timeout.checked_sub(t0.elapsed())?;
            self.read(Some(left.max(Duration::from_millis(1))));
        }
    }

    /// Blocks until an iMac announces itself, or `quit` is set.
    pub fn wait(&mut self, quit: &std::sync::atomic::AtomicBool) -> Option<Ipv4Addr> {
        while !quit.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(ip) = self.read(Some(Duration::from_millis(500))) {
                return Some(ip);
            }
        }
        None
    }

    /// Reads pending beacons; time since `ip` was last heard, if ever.
    pub fn age(&mut self, ip: Ipv4Addr) -> Option<Duration> {
        self.sock.set_nonblocking(true).ok();
        let mut buf = [0u8; 128];
        while let Ok((n, _)) = self.sock.recv_from(&mut buf) {
            match std::str::from_utf8(&buf[..n]).ok().and_then(parse_beacon) {
                Some(BeaconMsg::Here(seen)) => self.last_seen = Some((seen, Instant::now())),
                Some(BeaconMsg::Panel(seen, size)) => self.panel = Some((seen, size)),
                None => {}
            }
        }
        self.sock.set_nonblocking(false).ok();
        match self.last_seen {
            Some((seen, t)) if seen == ip => Some(t.elapsed()),
            _ => None,
        }
    }
}

/// Answers the receiver's clock probes on UDP PORT-5: "TDM-PING" + 8
/// bytes is echoed as "TDM-PONG" + the same 8 bytes + the sender's time in
/// microseconds since `epoch` (the zero of the RTP clock), little-endian.
/// From the round trip the receiver estimates the offset between the two
/// clocks and turns RTP timestamps into capture times on its own clock.
pub fn time_server(sock: UdpSocket, epoch: Instant, quit: &std::sync::atomic::AtomicBool) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = [0u8; 64];
    while !quit.load(std::sync::atomic::Ordering::Relaxed) {
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        if n != 16 || &buf[..8] != b"TDM-PING" {
            continue;
        }
        let now = epoch.elapsed().as_micros() as u64;
        let mut reply = [0u8; 24];
        reply[..8].copy_from_slice(b"TDM-PONG");
        reply[8..16].copy_from_slice(&buf[8..16]);
        reply[16..].copy_from_slice(&now.to_le_bytes());
        let _ = sock.send_to(&reply, from);
    }
}

/// State for the GNOME extension, in $XDG_RUNTIME_DIR/tdm/status.json.
pub fn write_status(state: &str, imac: Option<Ipv4Addr>, encoder: Option<&str>, device: Option<&str>) {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else { return };
    let dir = std::path::Path::new(&dir).join("tdm");
    let _ = std::fs::create_dir_all(&dir);
    let mut json = format!("{{\"state\": \"{state}\"");
    if let Some(ip) = imac {
        json += &format!(", \"imac\": \"{ip}\"");
    }
    if let Some(e) = encoder {
        json += &format!(", \"encoder\": \"{}\"", json_escape(e));
    }
    if let Some(d) = device {
        json += &format!(", \"device\": \"{}\"", json_escape(d));
    }
    json += "}";
    let tmp = dir.join("status.json.tmp");
    if std::fs::File::create(&tmp).and_then(|mut f| f.write_all(json.as_bytes())).is_ok() {
        let _ = std::fs::rename(tmp, dir.join("status.json"));
    }
}

/// $XDG_CONFIG_HOME/tdm, else ~/.config/tdm: where the tile (or the user)
/// keeps the settings the heartbeat carries.
pub fn config_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")))?;
    Some(base.join("tdm"))
}

/// Settings given on a sender's command line; each one set overrides its
/// file in config_dir().
#[derive(Clone, Copy, Default)]
pub struct Overrides {
    /// The iMac's backlight, 0-100 (%).
    pub brightness: Option<u8>,
    /// Page flips wait for the panel's refresh.
    pub vsync: Option<bool>,
}

impl Overrides {
    /// Parses --brightness N, --vsync and --no-vsync; false when `arg` is
    /// none of them. `value` gives the argument after `arg`.
    pub fn parse(
        &mut self,
        arg: &str,
        value: &mut dyn FnMut() -> Option<String>,
    ) -> Result<bool, String> {
        match arg {
            "--brightness" => {
                let v = value().and_then(|v| v.parse::<u8>().ok()).filter(|b| *b <= 100);
                self.brightness = Some(v.ok_or("--brightness: a percentage, 0 to 100")?);
            }
            "--vsync" => self.vsync = Some(true),
            "--no-vsync" => self.vsync = Some(false),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// The options Overrides::parse takes, for a sender's usage text.
pub const OVERRIDES_USAGE: &str = "  --brightness N     the iMac's backlight, 0 to 100 (%) (default: the file
                     ~/.config/tdm/brightness, else the iMac's own level)
  --vsync            frames wait for the iMac's refresh: no tearing, about
                     10 ms later on screen
  --no-vsync         frames are shown at once (default: the file
                     ~/.config/tdm/vsync holding 1 or 0, else at once)";

/// The heartbeat with the current settings appended: " b=<percent>" asks for
/// a backlight level, " v=1" for page flips that wait for the panel's
/// refresh. A setting not overridden comes from its file in config_dir()
/// (brightness: 0-100; vsync: 1 or 0), read on every call.
pub fn heartbeat_message(base: &str, overrides: Overrides) -> String {
    let read = |name: &str| -> Option<u8> {
        std::fs::read_to_string(config_dir()?.join(name)).ok()?.trim().parse().ok()
    };
    let mut msg = base.to_string();
    if let Some(b) = overrides.brightness.or_else(|| read("brightness")).filter(|b| *b <= 100) {
        msg += &format!(" b={b}");
    }
    if overrides.vsync.unwrap_or_else(|| read("vsync") == Some(1)) {
        msg += " v=1";
    }
    msg
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            c if (c as u32) < 0x20 => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod beacon_tests {
    use super::*;

    #[test]
    fn beacon_messages() {
        assert!(matches!(parse_beacon("TDM-HERE 192.168.0.135"), Some(BeaconMsg::Here(ip)) if ip == Ipv4Addr::new(192, 168, 0, 135)));
        assert!(matches!(
            parse_beacon("TDM-PANEL 192.168.0.135 5120x2880"),
            Some(BeaconMsg::Panel(_, (5120, 2880)))
        ));
        assert!(parse_beacon("TDM-PANEL 192.168.0.135").is_none());
        assert!(parse_beacon("TDM1 3840x2160@60 h264 1").is_none());
    }
}
