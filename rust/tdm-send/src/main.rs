// SPDX-License-Identifier: MIT
//! tdm-send: extends the GNOME desktop to an iMac running the target
//! display mode image.
//!
//! Mutter creates a virtual monitor (3840x2160 by default, the highest mode
//! the 2014/2015 iMac panel accepts under Linux), placed right of the other
//! monitors. Its frames arrive from PipeWire as DMA-BUFs and are converted
//! and encoded as low-delay H.264 by the GPU with VA-API, without a copy,
//! then sent as RTP. The pointer travels separately to the iMac's hardware
//! cursor. A heartbeat tells the iMac the stream's settings.
//!
//! With --to auto (the default) the sender waits for the iMac's beacon, and
//! exits with status 3 when it has not been heard for 10 s (so the virtual
//! monitor does not outlive the iMac); a service manager restarts it to
//! search again. Status 4: no GPU can encode.

#[allow(dead_code, unused_imports, non_upper_case_globals, non_camel_case_types, non_snake_case, clippy::all)]
mod va {
    include!(concat!(env!("OUT_DIR"), "/va.rs"));
}
mod audio;
mod capture;
mod gpus;
mod h264;
mod mutter;
mod net;
mod sender;
mod vaenc;

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const EXIT_IMAC_GONE: i32 = 3;
const EXIT_NO_ENCODER: i32 = 4;
const BEACON_LOST: Duration = Duration::from_secs(10);

static QUIT: AtomicBool = AtomicBool::new(false);
static GONE: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::Relaxed);
}

const USAGE: &str = "usage: tdm-send [options]
  --to IP|auto       receiver (default auto: the first iMac that announces itself)
  --port N           first UDP port (default 5000; also uses N-1..N-3 and N-5)
  --size WxH         virtual monitor size (default 3840x2160)
  --fps N            refresh rate (default 60)
  --qp N             constant quality, lower is sharper (default 14)
  --slices N         slices per frame, decoded in parallel (default 8)
  --scale S          GNOME scale of the iMac monitor (default 1.5)
  --device PATH|auto GPU render node to encode on (default auto)
  --cabac            CABAC entropy coding: a smaller stream, but the iMac
                     decodes it about 40% slower than the default CAVLC
  --no-audio         no 'iMac speakers' / 'iMac microphone' devices
  --stats            print rates and timings every 5 s
  --list-gpus        print the GPUs as JSON and exit
  --selftest FILE    encode colour bars to FILE (Annex B) and exit";

struct Opts {
    to: String,
    port: u16,
    width: u32,
    height: u32,
    fps: u32,
    qp: u8,
    slices: u32,
    scale: f64,
    device: String,
    stats: bool,
    cabac: bool,
    audio: bool,
}

fn parse() -> Result<(Opts, Option<String>), String> {
    let mut o = Opts {
        to: "auto".into(),
        port: 5000,
        width: 3840,
        height: 2160,
        fps: 60,
        qp: 14,
        slices: 8,
        scale: 1.5,
        device: "auto".into(),
        stats: false,
        cabac: false,
        audio: true,
    };
    let mut special = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        let bad = |name: &str| format!("bad value for {name}");
        match a.as_str() {
            "--to" => o.to = val("--to")?,
            "--port" => o.port = val("--port")?.parse().map_err(|_| bad("--port"))?,
            "--size" => {
                let v = val("--size")?;
                let (w, h) = v.split_once('x').ok_or(bad("--size"))?;
                o.width = w.parse().map_err(|_| bad("--size"))?;
                o.height = h.parse().map_err(|_| bad("--size"))?;
            }
            "--fps" => o.fps = val("--fps")?.parse().map_err(|_| bad("--fps"))?,
            "--qp" => o.qp = val("--qp")?.parse().map_err(|_| bad("--qp"))?,
            "--slices" => o.slices = val("--slices")?.parse().map_err(|_| bad("--slices"))?,
            "--scale" => o.scale = val("--scale")?.parse().map_err(|_| bad("--scale"))?,
            "--device" => o.device = val("--device")?,
            // The GPU path is the only encoder so far; "auto" and "vaapi" name it.
            "--encoder" => match val("--encoder")?.as_str() {
                "auto" | "vaapi" => {}
                other => return Err(format!("encoder {other} is not available (GPU only so far)")),
            },
            "--stats" => o.stats = true,
            "--cabac" => o.cabac = true,
            "--no-audio" => o.audio = false,
            "--list-gpus" => special = Some("list".to_string()),
            "--selftest" => special = Some(format!("selftest:{}", val("--selftest")?)),
            "-h" | "--help" => return Err(USAGE.into()),
            _ => return Err(format!("unknown option {a}\n{USAGE}")),
        }
    }
    Ok((o, special))
}

/// Colour bars (white, red, green, blue, black) through the whole GPU path.
fn selftest(o: &Opts, out: &str) -> Result<(), String> {
    let gpu = gpus::pick(&o.device)?;
    let d = vaenc::Display::open(&gpu.path)?;
    eprintln!("selftest on {} ({})", gpu.name, gpu.path);
    let (w, h) = (o.width, o.height);
    let cfg = vaenc::Config { width: w, height: h, fps: o.fps, qp: o.qp, slices: o.slices, cabac: o.cabac };
    let (mut conv, mut enc) = vaenc::open(d, cfg)?;
    let bars: [[u8; 4]; 5] = [[255, 255, 255, 0], [0, 0, 255, 0], [0, 255, 0, 0], [255, 0, 0, 0], [0, 0, 0, 0]];
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            px[(y * w as usize + x) * 4..][..4].copy_from_slice(&bars[x * bars.len() / w as usize]);
        }
    }
    let src = conv.upload_bgrx(&px)?;
    let mut file = std::fs::File::create(out).map_err(|e| e.to_string())?;
    for i in 0..10 {
        let t0 = Instant::now();
        conv.convert(src, i % vaenc::POOL)?;
        let t1 = Instant::now();
        let au = enc.encode(i % vaenc::POOL, i == 5)?;
        eprintln!(
            "frame {i}: convert {:.1} ms, encode {:.1} ms, {} bytes",
            (t1 - t0).as_secs_f64() * 1e3,
            t1.elapsed().as_secs_f64() * 1e3,
            au.len()
        );
        file.write_all(&au).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One sender per session: two would interleave streams on the iMac.
fn lock() -> Result<std::fs::File, String> {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let f = std::fs::File::create(format!("{dir}/tdm-send.lock")).map_err(|e| e.to_string())?;
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("tdm-send is already running".into());
    }
    Ok(f)
}

fn run(o: Opts) -> Result<(), (i32, String)> {
    let fail = |e: String| (1, e);
    let _lock = lock().map_err(fail)?;
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }

    let gpu = gpus::pick(&o.device).map_err(|e| (EXIT_NO_ENCODER, e))?;
    let node = std::fs::canonicalize(&gpu.path).map(|p| p.to_string_lossy().into_owned()).unwrap_or(gpu.path.clone());
    eprintln!("encoding on {} ({})", gpu.name, gpu.path);

    let mut beacon = net::Beacon::new().ok();
    let ip: Ipv4Addr = if o.to == "auto" {
        let b = beacon.as_mut().ok_or(fail("cannot listen for the iMac's beacon on UDP 4996".into()))?;
        net::write_status("searching", None, None, None);
        eprintln!("waiting for an iMac to announce itself...");
        match b.wait(&QUIT) {
            Some(ip) => ip,
            None => {
                net::write_status("stopped", None, None, None);
                return Ok(());
            }
        }
    } else {
        o.to.parse().map_err(|_| fail(format!("bad address {}", o.to)))?
    };
    eprintln!("found the iMac at {ip}");

    let d = vaenc::Display::open(&gpu.path).map_err(fail)?;
    let cfg = vaenc::Config { width: o.width, height: o.height, fps: o.fps, qp: o.qp, slices: o.slices, cabac: o.cabac };
    let (conv, enc) = vaenc::open(d, cfg).map_err(fail)?;
    let monitor = mutter::VirtualMonitor::new(o.width, o.height, o.fps as f64).map_err(fail)?;
    let audio_thread = o.audio.then(|| {
        let (imac, port) = (SocketAddrV4::new(ip, o.port), o.port);
        std::thread::spawn(move || match audio::run(imac, port, &QUIT) {
            Ok(()) => {}
            Err(e) => eprintln!("tdm-send: audio: {e}"),
        })
    });
    if o.audio {
        eprintln!("audio: 'iMac speakers' and 'iMac microphone' added");
    }

    let shared = sender::Shared::new();
    let rtp = net::Rtp::new(SocketAddrV4::new(ip, o.port)).map_err(|e| fail(e.to_string()))?;
    let keys = UdpSocket::bind(("0.0.0.0", o.port - 2)).map_err(|e| fail(format!("UDP {}: {e}", o.port - 2)))?;
    let epoch = Instant::now();
    let encoder = sender::EncoderThread { enc, shared: shared.clone(), rtp, keys, quit: &QUIT, stats: o.stats, epoch };
    let enc_thread = std::thread::spawn(move || encoder.run());
    let clock = UdpSocket::bind(("0.0.0.0", o.port - 5)).map_err(|e| fail(format!("UDP {}: {e}", o.port - 5)))?;
    let clock_thread = std::thread::spawn(move || net::time_server(clock, epoch, &QUIT));

    // Heartbeat, and the beacon: the iMac going away ends this sender.
    // The tile's settings ride on it: " b=<percent>" asks for a backlight
    // level, " v=1" for page flips that wait for the panel's refresh (no
    // tearing, about 10 ms later on screen).
    let hb = format!("TDM1 {}x{}@{} h264 1", o.width, o.height, o.fps);
    let hb_dst = SocketAddrV4::new(ip, o.port - 1);
    let setting = |name: &str| config_dir().map(|d| d.join(name));
    let (bright_file, vsync_file) = (setting("brightness"), setting("vsync"));
    let read = |f: &Option<std::path::PathBuf>| -> Option<u8> {
        std::fs::read_to_string(f.as_ref()?).ok()?.trim().parse().ok()
    };
    let hb_thread = std::thread::spawn(move || {
        let sock = UdpSocket::bind("0.0.0.0:0").ok();
        let mut t = 0u32;
        while !QUIT.load(Ordering::Relaxed) {
            let mut msg = hb.clone();
            if let Some(b) = read(&bright_file).filter(|b| *b <= 100) {
                msg += &format!(" b={b}");
            }
            if read(&vsync_file) == Some(1) {
                msg += " v=1";
            }
            if let Some(s) = &sock {
                let _ = s.send_to(msg.as_bytes(), hb_dst);
            }
            if t.is_multiple_of(4) {
                if let Some(age) = beacon.as_mut().and_then(|b| b.age(ip)) {
                    if age > BEACON_LOST {
                        eprintln!("the iMac at {ip} has not been heard for {} s", age.as_secs());
                        GONE.store(true, Ordering::Relaxed);
                        QUIT.store(true, Ordering::Relaxed);
                    }
                }
            }
            t += 1;
            std::thread::sleep(Duration::from_millis(250));
        }
    });

    // GNOME does not add the virtual monitor to the layout by itself.
    let scale = o.scale;
    std::thread::spawn(move || {
        for _ in 0..10 {
            std::thread::sleep(Duration::from_secs(1));
            match mutter::extend(scale) {
                Ok(Some(c)) => {
                    eprintln!("iMac monitor {c} placed right of the other monitors");
                    return;
                }
                Ok(None) => {}
                Err(e) => eprintln!("tdm-send: layout: {e}"),
            }
        }
    });

    net::write_status("streaming", Some(ip), Some("vaapi"), Some(&node));
    eprintln!("streaming {}x{}@{} to {ip}:{}", o.width, o.height, o.fps, o.port);
    let capture = sender::Capture::new(conv, shared, o.width, o.height, SocketAddrV4::new(ip, o.port - 3));
    let r = capture::run(monitor.node, o.width, o.height, o.fps, capture, &QUIT);

    QUIT.store(true, Ordering::Relaxed);
    let _ = enc_thread.join();
    let _ = hb_thread.join();
    let _ = clock_thread.join();
    if let Some(t) = audio_thread {
        let _ = t.join();
    }
    monitor.stop();
    net::write_status("stopped", None, None, None);
    r.map_err(fail)?;
    if GONE.load(Ordering::Relaxed) {
        return Err((EXIT_IMAC_GONE, "the iMac went away".into()));
    }
    Ok(())
}

fn main() {
    let (o, special) = match parse() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let r = match special.as_deref() {
        Some("list") => {
            println!("{}", gpus::to_json(&gpus::list()));
            Ok(())
        }
        Some(s) if s.starts_with("selftest:") => selftest(&o, &s["selftest:".len()..]).map_err(|e| (1, e)),
        _ => run(o),
    };
    if let Err((code, e)) = r {
        eprintln!("tdm-send: {e}");
        std::process::exit(code);
    }
}

/// $XDG_CONFIG_HOME/tdm, else ~/.config/tdm.
fn config_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")))?;
    Some(base.join("tdm"))
}
