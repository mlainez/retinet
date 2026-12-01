// SPDX-License-Identifier: MIT
//! tdm-send for macOS 15 and newer: extends the desktop to a Retina 5K iMac
//! running the Retinet image.
//!
//! macOS gets a virtual display (the iMac); ScreenCaptureKit captures it,
//! VideoToolbox encodes H.264 in its low-latency mode, and the frames go to
//! the iMac as RTP with the same heartbeat, keyframe requests and clock
//! probes as the Linux sender (tdm-proto). The pointer is drawn into the
//! picture.

#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod display;
#[cfg(target_os = "macos")]
mod encoder;

const USAGE: &str = "usage: tdm-send [options]
  --to IP|auto       receiver (default auto: the first iMac that announces itself)
  --port N           first UDP port (default 5000; also uses N-1, N-2 and N-5)
  --points WxH       size of the iMac display in points (default 1920x1080;
                     HiDPI, so the stream is twice that in pixels)
  --fps N            refresh rate (default 60)
  --bitrate N        megabits per second (default 50)
  --stats            print rates every 5 s";

#[cfg(target_os = "macos")]
fn usage() -> String {
    format!("{USAGE}\n{}", tdm_proto::OVERRIDES_USAGE)
}
#[cfg(not(target_os = "macos"))]
fn usage() -> String {
    USAGE.into()
}

struct Opts {
    to: String,
    port: u16,
    points: (u32, u32),
    fps: u32,
    bitrate: u32,
    stats: bool,
    #[cfg(target_os = "macos")]
    overrides: tdm_proto::Overrides,
}

fn parse() -> Result<Opts, String> {
    let mut o = Opts {
        to: "auto".into(),
        port: 5000,
        points: (1920, 1080),
        fps: 60,
        bitrate: 50,
        stats: false,
        #[cfg(target_os = "macos")]
        overrides: Default::default(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        #[cfg(target_os = "macos")]
        if o.overrides.parse(&a, &mut || args.next())? {
            continue;
        }
        let mut val = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--to" => o.to = val("--to")?,
            "--port" => o.port = val("--port")?.parse().map_err(|_| "--port: a number")?,
            "--points" => {
                let v = val("--points")?;
                let (w, h) = v.split_once('x').ok_or("--points: WxH")?;
                o.points = (w.parse().map_err(|_| "--points: WxH")?, h.parse().map_err(|_| "--points: WxH")?);
            }
            "--fps" => o.fps = val("--fps")?.parse().map_err(|_| "--fps: a number")?,
            "--bitrate" => o.bitrate = val("--bitrate")?.parse().map_err(|_| "--bitrate: a number")?,
            "--stats" => o.stats = true,
            "-h" | "--help" => return Err(usage()),
            _ => return Err(format!("unknown option {a}\n{}", usage())),
        }
    }
    if o.port < 10 || o.fps == 0 || o.bitrate == 0 {
        return Err(usage());
    }
    Ok(o)
}

#[cfg(not(target_os = "macos"))]
fn main() {
    let _ = parse;
    eprintln!("this is the macOS sender; on Linux use rust/tdm-send");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn main() {
    match parse() {
        Ok(o) => {
            if let Err(e) = mac::run(o) {
                eprintln!("tdm-send: {e}");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{capture, display, encoder, Opts};
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tdm_proto as net;

    static QUIT: AtomicBool = AtomicBool::new(false);
    /// The iMac stops answering for this long: it is gone (restarted).
    const BEACON_LOST: Duration = Duration::from_secs(10);

    extern "C" fn on_signal(_: libc::c_int) {
        QUIT.store(true, Ordering::Relaxed);
    }

    pub fn run(o: Opts) -> Result<(), String> {
        unsafe {
            libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        }
        let mut beacon = net::Beacon::new().ok();
        let ip: Ipv4Addr = if o.to == "auto" {
            eprintln!("tdm-send: looking for an iMac on the network…");
            beacon
                .as_mut()
                .ok_or("cannot listen for the iMac's beacon (UDP 4996)")?
                .wait(&QUIT)
                .ok_or("stopped")?
        } else {
            o.to.parse().map_err(|_| format!("--to: not an IPv4 address: {}", o.to))?
        };
        let (pw, ph) = (o.points.0 * 2, o.points.1 * 2);
        eprintln!("tdm-send: iMac at {ip}, {}x{} points ({pw}x{ph} pixels) at {} Hz", o.points.0, o.points.1, o.fps);

        let vdisplay = display::VirtualDisplay::new(o.points, o.fps)?;
        let scdisplay = capture::find_display(vdisplay.id)?;
        if let Err(e) = display::select_hidpi(vdisplay.id, (pw as usize, ph as usize)) {
            eprintln!("tdm-send: {e}");
        }
        match display::current_mode(vdisplay.id) {
            Some((w, h, px, py, hz)) => {
                eprintln!("tdm-send: the iMac display is {w}x{h} points, {px}x{py} pixels, {hz:.0} Hz")
            }
            None => eprintln!("tdm-send: the iMac display's mode is unknown"),
        }

        let epoch = Instant::now();
        let rtp = net::Rtp::new(SocketAddrV4::new(ip, o.port)).map_err(|e| format!("RTP: {e}"))?;
        let output = Arc::new(encoder::Output {
            rtp: Mutex::new(rtp),
            epoch,
            captured: Default::default(),
            sent: Default::default(),
            bytes: Default::default(),
            encode_us: Default::default(),
        });
        let enc = Arc::new(encoder::Encoder::new(pw, ph, o.fps, o.bitrate * 1_000_000, output)?);
        eprintln!(
            "tdm-send: H.264 {pw}x{ph} at {} Mb/s on the {} encoder",
            o.bitrate,
            match enc.hardware {
                Some(true) => "hardware",
                Some(false) => "software (CPU)",
                None => "(unknown)",
            }
        );

        // Keyframe requests from the iMac (after loss, or when it starts).
        let keys = UdpSocket::bind(("0.0.0.0", o.port - 2)).map_err(|e| format!("UDP {}: {e}", o.port - 2))?;
        keys.set_read_timeout(Some(Duration::from_millis(200))).ok();
        let key_enc = enc.clone();
        let key_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            while !QUIT.load(Ordering::Relaxed) {
                if let Ok(n) = keys.recv(&mut buf) {
                    if buf[..n].starts_with(b"TDM-KEY") {
                        key_enc.keyframe();
                    }
                }
            }
        });
        // Clock probes, for the iMac's latency measurement.
        let clock = UdpSocket::bind(("0.0.0.0", o.port - 5)).map_err(|e| format!("UDP {}: {e}", o.port - 5))?;
        let clock_thread = std::thread::spawn(move || net::time_server(clock, epoch, &QUIT));

        let cap = capture::Capture::start(&scdisplay, pw, ph, o.fps, enc.clone())?;
        eprintln!("tdm-send: streaming to {ip}");

        // Heartbeat (with the settings), and the beacon: the iMac going away
        // ends this sender.
        let hb = format!("TDM1 {pw}x{ph}@{} h264 1", o.fps);
        let hb_sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        let hb_dst = SocketAddrV4::new(ip, o.port - 1);
        let (mut t, mut last_stats, mut gone) = (0u32, Instant::now(), false);
        while !QUIT.load(Ordering::Relaxed) {
            let _ = hb_sock.send_to(net::heartbeat_message(&hb, o.overrides).as_bytes(), hb_dst);
            if t.is_multiple_of(4) && o.to == "auto" {
                if let Some(age) = beacon.as_mut().and_then(|b| b.age(ip)) {
                    if age > BEACON_LOST {
                        eprintln!("tdm-send: the iMac at {ip} has not been heard for {} s", age.as_secs());
                        gone = true;
                        QUIT.store(true, Ordering::Relaxed);
                    }
                }
            }
            if o.stats && last_stats.elapsed() >= Duration::from_secs(5) {
                let secs = last_stats.elapsed().as_secs_f64();
                let out = enc.output();
                let captured = out.captured.swap(0, Ordering::Relaxed);
                let frames = out.sent.swap(0, Ordering::Relaxed);
                let bytes = out.bytes.swap(0, Ordering::Relaxed);
                let encode_us = out.encode_us.swap(0, Ordering::Relaxed);
                eprintln!(
                    "tdm-send: {:.1} fps captured, {:.1} encoded and sent ({:.1} ms per frame), {:.1} Mb/s",
                    captured as f64 / secs,
                    frames as f64 / secs,
                    encode_us as f64 / 1e3 / frames.max(1) as f64,
                    bytes as f64 * 8.0 / secs / 1e6
                );
                last_stats = Instant::now();
            }
            t += 1;
            std::thread::sleep(Duration::from_millis(250));
        }
        drop(cap);
        drop(vdisplay);
        let _ = key_thread.join();
        let _ = clock_thread.join();
        if gone {
            std::process::exit(3);
        }
        Ok(())
    }
}
