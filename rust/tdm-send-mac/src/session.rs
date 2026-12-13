// SPDX-License-Identifier: MIT
//! One streaming session: find the iMac, give macOS a virtual display for
//! it, capture, encode and send until stopped or until the iMac goes away.
//! The command line runs one; the menu bar app runs one after another while
//! streaming is on.

use crate::{capture, display, encoder};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tdm_proto as net;

/// The iMac stops answering for this long: it is gone (restarted).
const BEACON_LOST: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct Config {
    /// The iMac to stream to; None waits for the first that announces itself.
    pub to: Option<Ipv4Addr>,
    pub port: u16,
    /// Stream at the iMac panel's own resolution (5120x2880 on the Retina
    /// 5K iMac) when it reports it; otherwise 3840x2160.
    pub native: bool,
    /// "Looks like" size to switch the display to, in points; None keeps
    /// the one macOS remembers (chosen in System Settings), if HiDPI.
    pub points: Option<(u32, u32)>,
    pub fps: u32,
    /// Megabits per second.
    pub bitrate: u32,
    pub overrides: net::Overrides,
    /// Send the Mac's sound to the iMac's speakers.
    pub audio: bool,
    /// Print progress to stderr.
    pub verbose: bool,
    /// Also print rates every 5 s.
    pub stats: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            to: None,
            port: 5000,
            native: false,
            points: None,
            fps: 60,
            bitrate: 50,
            overrides: Default::default(),
            audio: true,
            verbose: false,
            stats: false,
        }
    }
}

/// What a session is doing, for a status display.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Searching,
    Starting(Ipv4Addr),
    Streaming {
        imac: Ipv4Addr,
        /// Frames sent per second, over the last 5 s.
        fps: f64,
        mbps: f64,
        /// VideoToolbox encodes on the GPU (false: on the CPU).
        hardware: Option<bool>,
        /// The stream's size in pixels.
        pixels: (u32, u32),
    },
    Stopped,
    Failed(String),
}

pub enum End {
    Stopped,
    ImacGone(Ipv4Addr),
}

fn log(cfg: &Config, msg: &str) {
    if cfg.verbose {
        eprintln!("tdm-send: {msg}");
    }
}

/// Runs a session until `quit` is set or the iMac goes away. `status` is
/// kept up to date. With `watch`, the session starts on the best link the
/// app has already heard instead of waiting for beacons.
pub fn run(cfg: &Config, watch: Option<&net::Watch>, quit: &Arc<AtomicBool>, status: &Mutex<Status>) -> Result<End, String> {
    let set = |s: Status| *status.lock().unwrap() = s;
    let mut beacon = net::Beacon::new().ok();
    let ip = match cfg.to.or_else(|| watch.and_then(net::Watch::best)) {
        Some(ip) => ip,
        None => {
            set(Status::Searching);
            log(cfg, "looking for an iMac on the network…");
            let b = beacon.as_mut().ok_or("cannot listen for the iMac's beacon (UDP 4996)")?;
            match b.wait(quit) {
                Some(ip) => ip,
                None => return Ok(End::Stopped),
            }
        }
    };
    set(Status::Starting(ip));
    // The stream: the panel's own pixels, or 4K.
    let panel = if cfg.native {
        let p = match beacon.as_mut() {
            Some(b) => b.panel(ip, Duration::from_secs(2)),
            None => net::Beacon::new().ok().and_then(|mut b| b.panel(ip, Duration::from_secs(2))),
        };
        if p.is_none() {
            log(cfg, "the iMac does not report its panel (an image before Retinet 0.3): streaming 3840x2160");
        }
        p
    } else {
        None
    };
    let (pw, ph) = panel.unwrap_or((3840, 2160));
    let modes = display::looks_like((pw, ph));
    let default = (pw / 2, ph / 2);
    log(cfg, &format!("iMac at {ip}, streaming {pw}x{ph} pixels at {} Hz", cfg.fps));

    let vdisplay = display::VirtualDisplay::new((pw, ph), &modes, cfg.fps)?;
    // A "looks like" size asked for, else macOS's choice if it is HiDPI,
    // else the panel's half (2560x1440 on 5K, 1920x1080 on 4K).
    let hidpi = |m: Option<(usize, usize, usize, usize, f64)>| m.is_some_and(|(w, _, px, _, _)| px == w * 2);
    let want = match cfg.points {
        Some(p) => Some(p),
        None if hidpi(display::current_mode(vdisplay.id)) => None,
        None => Some(default),
    };
    if let Some((w, h)) = want {
        if let Err(e) = display::select_hidpi(vdisplay.id, (w as usize, h as usize)) {
            log(cfg, &e);
        }
    }
    match display::current_mode(vdisplay.id) {
        Some((w, h, px, py, hz)) => log(
            cfg,
            &format!("the iMac display looks like {w}x{h}, rendered at {px}x{py}, {hz:.0} Hz; streamed at {pw}x{ph}"),
        ),
        None => log(cfg, "the iMac display's mode is unknown"),
    }

    let epoch = Instant::now();
    let enc = Arc::new(encoder::Video::new(
        pw,
        ph,
        cfg.fps,
        cfg.bitrate * 1_000_000,
        SocketAddrV4::new(ip, cfg.port),
        epoch,
    )?);
    let parts = enc.parts();
    let hardware = enc.hardware();
    let halves = if parts > 1 { format!(" as {parts} halves side by side") } else { String::new() };
    log(
        cfg,
        &format!(
            "H.264 {pw}x{ph}{halves} at {} Mb/s on the {} encoder",
            cfg.bitrate,
            match hardware {
                Some(true) => "hardware",
                Some(false) => "software (CPU)",
                None => "(unknown)",
            }
        ),
    );

    // Keyframe requests from the iMac (after loss, or when it starts).
    let keys = UdpSocket::bind(("0.0.0.0", cfg.port - 2)).map_err(|e| format!("UDP {}: {e}", cfg.port - 2))?;
    keys.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let (key_enc, key_quit) = (enc.clone(), quit.clone());
    let key_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        while !key_quit.load(Ordering::Relaxed) {
            if let Ok(n) = keys.recv(&mut buf) {
                if buf[..n].starts_with(b"TDM-KEY") {
                    key_enc.keyframe();
                }
            }
        }
    });
    // Clock probes, for the iMac's latency measurement.
    let clock = UdpSocket::bind(("0.0.0.0", cfg.port - 5)).map_err(|e| format!("UDP {}: {e}", cfg.port - 5))?;
    let clock_quit = quit.clone();
    let clock_thread = std::thread::spawn(move || net::time_server(clock, epoch, &clock_quit));

    let speaker = if cfg.audio {
        match crate::audio::Speaker::new(SocketAddrV4::new(ip, cfg.port + 10)) {
            Ok(s) => Some(s),
            Err(e) => {
                log(cfg, &format!("the Mac's sound is not sent: {e}"));
                None
            }
        }
    } else {
        None
    };
    // The sound moves to the iMac with a Core Audio tap that mutes the Mac;
    // without one (no permission), ScreenCaptureKit captures it and the Mac
    // keeps playing it too. Not with 5K halves: a capture of the sound
    // alongside them leaves the second half without its picture.
    let mut tap = None;
    let speaker = match speaker {
        Some(s) => {
            let shared = Arc::new(Mutex::new(s));
            match crate::tap::Tap::start(shared.clone()) {
                Ok(t) => {
                    tap = Some(t);
                    log(cfg, &format!("the Mac's sound moves to the iMac's speakers (UDP {})", cfg.port + 10));
                    None
                }
                Err(e) if parts > 1 => {
                    log(cfg, &format!("{e}: the Mac's sound stays on the Mac"));
                    None
                }
                Err(e) => {
                    log(cfg, &format!("{e}: the Mac's sound plays on both"));
                    Arc::try_unwrap(shared).ok().map(|m| m.into_inner().unwrap())
                }
            }
        }
        None => None,
    };
    let cap = capture::Capture::start(vdisplay.id, pw, ph, cfg.fps, enc.clone(), speaker);
    let mut cap = match cap {
        Ok(c) => c,
        Err(e) => {
            quit.store(true, Ordering::Relaxed);
            let _ = key_thread.join();
            let _ = clock_thread.join();
            return Err(e);
        }
    };
    set(Status::Streaming { imac: ip, fps: 0.0, mbps: 0.0, hardware, pixels: (pw, ph) });
    // The pointer, on the iMac's hardware cursor.
    let (cursor_quit, display_id) = (quit.clone(), vdisplay.id);
    let cursor_dst = SocketAddrV4::new(ip, cfg.port - 3);
    let cursor_thread = std::thread::spawn(move || crate::cursor::run(display_id, (pw, ph), cursor_dst, &cursor_quit));
    log(cfg, &format!("streaming to {ip}"));

    // Heartbeat (with the settings), and the beacon: the iMac going away
    // ends the session.
    let hb = format!("TDM1 {pw}x{ph}@{} h264 {parts}", cfg.fps);
    let hb_sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    let hb_dst = SocketAddrV4::new(ip, cfg.port - 1);
    let (mut t, mut last_stats, mut gone) = (0u32, Instant::now(), false);
    while !quit.load(Ordering::Relaxed) {
        let _ = hb_sock.send_to(net::heartbeat_message(&hb, cfg.overrides).as_bytes(), hb_dst);
        if t.is_multiple_of(4) {
            if let Err(e) = cap.follow() {
                log(cfg, &e);
            }
        }
        if t.is_multiple_of(4) && cfg.to.is_none() {
            if let Some(age) = beacon.as_mut().and_then(|b| b.age(ip)) {
                if age > BEACON_LOST {
                    log(cfg, &format!("the iMac at {ip} has not been heard for {} s", age.as_secs()));
                    gone = true;
                    break;
                }
            }
        }
        if last_stats.elapsed() >= Duration::from_secs(5) {
            let secs = last_stats.elapsed().as_secs_f64();
            let st = enc.take_stats();
            let (fps, mbps) = (st.sent as f64 / secs, st.bytes as f64 * 8.0 / secs / 1e6);
            set(Status::Streaming { imac: ip, fps, mbps, hardware, pixels: (pw, ph) });
            if cfg.stats {
                log(
                    cfg,
                    &format!(
                        "{:.1} fps captured ({} dropped), {fps:.1} encoded and sent, {mbps:.1} Mb/s; \
                         per picture: hand-off {:.1} ms, capture to encoded {:.1} ms",
                        st.delivered as f64 / secs,
                        st.dropped,
                        st.submit_ms,
                        st.encode_ms,
                    ),
                );
            }
            last_stats = Instant::now();
        }
        t += 1;
        std::thread::sleep(Duration::from_millis(250));
    }
    quit.store(true, Ordering::Relaxed);
    // The Mac gets its sound back first.
    drop(tap);
    drop(cap);
    drop(vdisplay);
    let _ = key_thread.join();
    let _ = clock_thread.join();
    let _ = cursor_thread.join();
    Ok(if gone { End::ImacGone(ip) } else { End::Stopped })
}
