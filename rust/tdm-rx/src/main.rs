//! tdm-rx: shows the stream from tdm-send on the iMac's panel.
//!
//! Four threads, so the stages overlap instead of adding up:
//!   network  RTP into access units; on packet loss, drops units until the
//!            next IDR and asks the sender for one ("TDM-KEY", UDP PORT-2)
//!   decode   libavcodec with slice threads, low delay
//!   display  (main) newest picture -> textures -> shader -> page flip
//!   cursor   pointer packets -> hardware cursor plane
//!
//! Environment (set by tdm from the heartbeat): PORT (5000), CODEC (h264 or
//! hevc), W and H (stream size), SENDER (its address, for keyframe
//! requests); TDM_TEARING=1 flips without waiting for vblank;
//! TDM_NODISPLAY=1 receives and decodes only, printing statistics.

#[allow(dead_code, unused_imports, non_upper_case_globals, non_camel_case_types, non_snake_case, clippy::all)]
mod av {
    include!("av_ffmpeg6.rs");
}
mod cursor;
mod decode;
mod display;
mod rtp;

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::Relaxed);
}

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Keyframe requests to the sender, at most one per 200 ms.
struct KeyRequests {
    sock: Option<UdpSocket>,
    to: Option<SocketAddr>,
    last: Mutex<Option<Instant>>,
}

impl KeyRequests {
    fn send(&self) {
        let mut last = self.last.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_millis(200)) {
            return;
        }
        if let (Some(s), Some(to)) = (&self.sock, self.to) {
            let _ = s.send_to(b"TDM-KEY", to);
        }
        *last = Some(Instant::now());
    }
}

#[derive(Default)]
struct Stats {
    received: AtomicU32,
    dropped: AtomicU32,
    decoded: AtomicU32,
    decode_us: AtomicU64,
    lost_packets: AtomicU32,
}

struct Latest {
    slot: Mutex<Option<(decode::Picture, Instant)>>,
    ready: Condvar,
}

/// UDP socket with a receive buffer large enough for keyframe bursts.
fn video_socket(port: u16) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind(("0.0.0.0", port))?;
    let size: libc::c_int = 16 << 20;
    unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(&s),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &size as *const _ as *const libc::c_void,
            4,
        );
    }
    s.set_read_timeout(Some(Duration::from_millis(100)))?;
    Ok(s)
}

fn network(sock: UdpSocket, hevc: bool, tx: mpsc::Sender<rtp::AccessUnit>, keys: Arc<KeyRequests>, stats: Arc<Stats>) {
    let mut depack = rtp::Depacketizer::new(hevc);
    let mut buf = vec![0u8; 65536];
    let mut units = Vec::new();
    let mut waiting_idr = true;
    while !QUIT.load(Ordering::Relaxed) {
        let Ok(n) = sock.recv(&mut buf) else { continue };
        depack.push(&buf[..n], Instant::now(), &mut units);
        for au in units.drain(..) {
            stats.received.fetch_add(1, Ordering::Relaxed);
            if au.broken {
                waiting_idr = true;
                keys.send();
            }
            if au.broken || (waiting_idr && !au.idr) {
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            waiting_idr = false;
            if tx.send(au).is_err() {
                return;
            }
        }
        stats.lost_packets.store(depack.lost, Ordering::Relaxed);
    }
}

fn decoder(mut dec: decode::Decoder, rx: mpsc::Receiver<rtp::AccessUnit>, latest: Arc<Latest>, stats: Arc<Stats>) {
    while !QUIT.load(Ordering::Relaxed) {
        let Ok(au) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
        let t0 = Instant::now();
        if let Some(pic) = dec.decode(&au.data) {
            stats.decoded.fetch_add(1, Ordering::Relaxed);
            stats.decode_us.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            // Only the newest picture waits for the display.
            *latest.slot.lock().unwrap() = Some((pic, au.arrival));
            latest.ready.notify_one();
        }
    }
}

fn run() -> Result<(), String> {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    let port: u16 = env("PORT", 5000);
    let hevc = std::env::var("CODEC").is_ok_and(|c| c == "hevc");
    let tearing = std::env::var("TDM_TEARING").is_ok_and(|v| v == "1");
    let sender: Option<std::net::IpAddr> = std::env::var("SENDER").ok().and_then(|s| s.parse().ok());

    if std::env::var("TDM_NODISPLAY").is_ok_and(|v| v == "1") {
        return run_nodisplay(port, hevc, sender);
    }
    let card = Arc::new(display::open_card()?);
    let out = display::pick_output(&card)?;
    let mut disp = display::Display::new(card.clone(), out, tearing)?;
    let (mw, mh) = disp.mode_size();
    let stream = (env("W", mw as u32), env("H", mh as u32));

    let keys = Arc::new(KeyRequests {
        sock: UdpSocket::bind("0.0.0.0:0").ok(),
        to: sender.map(|ip| SocketAddr::new(ip, port - 2)),
        last: Mutex::new(None),
    });
    let stats = Arc::new(Stats::default());
    let latest = Arc::new(Latest { slot: Mutex::new(None), ready: Condvar::new() });
    let (tx, rx) = mpsc::channel();

    let sock = video_socket(port).map_err(|e| format!("UDP {port}: {e}"))?;
    let dec = decode::Decoder::new(hevc, 4)?;
    let threads = vec![
        {
            let (keys, stats) = (keys.clone(), stats.clone());
            std::thread::spawn(move || network(sock, hevc, tx, keys, stats))
        },
        {
            let (latest, stats) = (latest.clone(), stats.clone());
            std::thread::spawn(move || decoder(dec, rx, latest, stats))
        },
        {
            let c = cursor::CursorThread {
                card: card.clone(),
                crtc: disp.crtc(),
                mode: (mw, mh),
                stream,
                port: port - 3,
                mode_set: disp.mode_set.clone(),
                quit: &QUIT,
            };
            std::thread::spawn(move || {
                if let Err(e) = c.run() {
                    eprintln!("tdm-rx: no hardware cursor: {e}");
                }
            })
        },
    ];

    keys.send();
    let mut last_picture = Instant::now();
    let (mut t0, mut shown, mut lat, mut draw) = (Instant::now(), 0u32, Duration::ZERO, Duration::ZERO);
    while !QUIT.load(Ordering::Relaxed) {
        let next = {
            let slot = latest.slot.lock().unwrap();
            let (mut slot, _) = latest
                .ready
                .wait_timeout_while(slot, Duration::from_millis(100), |s| s.is_none())
                .unwrap();
            slot.take()
        };
        // Nothing for a second: the start was missed or a keyframe lost.
        if next.is_none() && last_picture.elapsed() > Duration::from_secs(1) {
            keys.send();
        }
        if let Some((pic, arrival)) = next {
            last_picture = Instant::now();
            let t = Instant::now();
            disp.draw(&pic);
            draw += t.elapsed();
            disp.present(&QUIT)?;
            lat += arrival.elapsed();
            shown += 1;
        }
        let secs = t0.elapsed().as_secs_f64();
        if secs >= 5.0 {
            let dec = stats.decoded.swap(0, Ordering::Relaxed);
            eprintln!(
                "tdm-rx: {:.1} fps received, {:.1} decoded ({:.1} ms), {:.1} shown (upload+draw {:.1} ms), \
                 arrival to display {:.1} ms, {} dropped, {} packets lost",
                stats.received.swap(0, Ordering::Relaxed) as f64 / secs,
                dec as f64 / secs,
                stats.decode_us.swap(0, Ordering::Relaxed) as f64 / 1e3 / dec.max(1) as f64,
                shown as f64 / secs,
                draw.as_secs_f64() * 1e3 / shown.max(1) as f64,
                lat.as_secs_f64() * 1e3 / shown.max(1) as f64,
                stats.dropped.swap(0, Ordering::Relaxed),
                stats.lost_packets.load(Ordering::Relaxed)
            );
            (t0, shown, lat, draw) = (Instant::now(), 0, Duration::ZERO, Duration::ZERO);
        }
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

/// Network and decoding without a display: a test of everything but KMS.
fn run_nodisplay(port: u16, hevc: bool, sender: Option<std::net::IpAddr>) -> Result<(), String> {
    let keys = Arc::new(KeyRequests {
        sock: UdpSocket::bind("0.0.0.0:0").ok(),
        to: sender.map(|ip| SocketAddr::new(ip, port - 2)),
        last: Mutex::new(None),
    });
    let stats = Arc::new(Stats::default());
    let latest = Arc::new(Latest { slot: Mutex::new(None), ready: Condvar::new() });
    let (tx, rx) = mpsc::channel();
    let sock = video_socket(port).map_err(|e| format!("UDP {port}: {e}"))?;
    let dec = decode::Decoder::new(hevc, 4)?;
    let (k, st) = (keys.clone(), stats.clone());
    let net = std::thread::spawn(move || network(sock, hevc, tx, k, st));
    let (l, st) = (latest.clone(), stats.clone());
    let dt = std::thread::spawn(move || decoder(dec, rx, l, st));
    keys.send();
    let (mut t0, mut lat, mut n, mut first) = (Instant::now(), Duration::ZERO, 0u32, true);
    while !QUIT.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(5));
        if let Some((pic, arrival)) = latest.slot.lock().unwrap().take() {
            lat += arrival.elapsed();
            n += 1;
            if first {
                let f = pic.frame();
                eprintln!("tdm-rx: first picture {}x{} format {}", f.width, f.height, f.format);
                first = false;
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        if secs >= 5.0 {
            let dec = stats.decoded.swap(0, Ordering::Relaxed);
            eprintln!(
                "tdm-rx: {:.1} fps received, {:.1} decoded ({:.1} ms), arrival to decoded {:.1} ms, {} dropped, {} packets lost",
                stats.received.swap(0, Ordering::Relaxed) as f64 / secs,
                dec as f64 / secs,
                stats.decode_us.swap(0, Ordering::Relaxed) as f64 / 1e3 / dec.max(1) as f64,
                lat.as_secs_f64() * 1e3 / n.max(1) as f64,
                stats.dropped.swap(0, Ordering::Relaxed),
                stats.lost_packets.load(Ordering::Relaxed)
            );
            (t0, lat, n) = (Instant::now(), Duration::ZERO, 0);
        }
    }
    let _ = net.join();
    let _ = dt.join();
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("tdm-rx: {e}");
        std::process::exit(1);
    }
}
