// SPDX-License-Identifier: MIT
//! tdm-send for macOS 15 and newer: the command line of the macOS sender
//! (see lib.rs). Streams until Ctrl+C or until the iMac goes away.

const USAGE: &str = "usage: tdm-send [options]
  --to IP|auto       receiver (default auto: the first iMac that announces itself)
  --port N           first UDP port (default 5000; also uses N-1, N-2 and N-5)
  --native           stream at the iMac panel's own resolution (5120x2880
                     on the Retina 5K iMac) when it reports it; otherwise
                     3840x2160 (the default)
  --points WxH       the size the iMac display looks like (HiDPI, rendered
                     at twice that and scaled to the stream); default: the
                     size chosen in System Settings, else half the stream
  --fps N            refresh rate (default 60)
  --bitrate N        megabits per second (default 50)
  --stats            print rates every 5 s
  --no-audio         keep the Mac's sound on the Mac (by default it also
                     plays on the iMac's speakers)
  --bench            measure this Mac's H.264 encoder and 5K crop, then exit
                     (no iMac needed)";

#[cfg(not(target_os = "macos"))]
fn main() {
    let _ = USAGE;
    eprintln!("this is the macOS sender; on Linux use rust/tdm-send");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn main() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use tdm_send_mac::session::{self, End, Status};

    static QUIT: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    extern "C" fn on_signal(_: libc::c_int) {
        if let Some(q) = QUIT.get() {
            q.store(true, Ordering::Relaxed);
        }
    }

    let usage = || format!("{USAGE}\n{}", tdm_proto::OVERRIDES_USAGE);
    let parse = || -> Result<session::Config, String> {
        let mut c = session::Config { verbose: true, ..Default::default() };
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            if c.overrides.parse(&a, &mut || args.next())? {
                continue;
            }
            let mut val = |name: &str| args.next().ok_or(format!("{name} needs a value"));
            match a.as_str() {
                "--to" => {
                    let v = val("--to")?;
                    c.to = (v != "auto")
                        .then(|| v.parse().map_err(|_| format!("--to: not an IPv4 address: {v}")))
                        .transpose()?;
                }
                "--port" => c.port = val("--port")?.parse().map_err(|_| "--port: a number")?,
                "--points" => {
                    let v = val("--points")?;
                    let (w, h) = v.split_once('x').ok_or("--points: WxH")?;
                    c.points = Some((w.parse().map_err(|_| "--points: WxH")?, h.parse().map_err(|_| "--points: WxH")?));
                }
                "--fps" => c.fps = val("--fps")?.parse().map_err(|_| "--fps: a number")?,
                "--bitrate" => c.bitrate = val("--bitrate")?.parse().map_err(|_| "--bitrate: a number")?,
                "--stats" => c.stats = true,
                "--native" => c.native = true,
                "--no-audio" => c.audio = false,
                "-h" | "--help" => return Err(usage()),
                _ => return Err(format!("unknown option {a}\n{}", usage())),
            }
        }
        if c.port < 10 || c.fps == 0 || c.bitrate == 0 {
            return Err(usage());
        }
        Ok(c)
    };
    if std::env::args().any(|a| a == "--bench") {
        let r = tdm_send_mac::bench(&mut |line| println!("{line}"));
        if let Err(e) = r {
            eprintln!("tdm-send: {e}");
            std::process::exit(1);
        }
        return;
    }
    let cfg = match parse() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    let quit = QUIT.get_or_init(|| Arc::new(AtomicBool::new(false))).clone();
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    let status = Mutex::new(Status::Stopped);
    match session::run(&cfg, None, &quit, &status) {
        Ok(End::Stopped) => {}
        Ok(End::ImacGone(_)) => std::process::exit(3),
        Err(e) => {
            eprintln!("tdm-send: {e}");
            std::process::exit(1);
        }
    }
}
