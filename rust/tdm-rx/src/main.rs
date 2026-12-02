// SPDX-License-Identifier: MIT
//! tdm-rx: shows the stream from tdm-send on the iMac's panel.
//!
//! Four threads, so the stages overlap instead of adding up:
//!   network  RTP into access units; on packet loss, drops units until the
//!            next IDR and asks the sender for one ("TDM-KEY", UDP PORT-2)
//!   decode   libavcodec with slice threads, low delay
//!   display  (main) newest picture -> textures -> shader -> page flip
//!   cursor   pointer packets -> hardware cursor plane
//!
//! TILES=2: the stream is two pictures side by side (the left and right
//! halves of a 5120x2880 frame, each within H.264's size limits), on PORT
//! and PORT+1, each with its own network and decode threads; a frame is
//! shown once both halves with the same RTP timestamp are decoded.
//!
//! Environment (set by tdm from the heartbeat): PORT (5000), CODEC (h264 or
//! hevc), W and H (stream size), TILES (1 or 2), SENDER (its address, for keyframe
//! requests), VIDEO_FD (an inherited UDP socket to read instead of
//! binding PORT: tdm's AirPlay socket); flips happen without waiting for vblank (TDM_TEARING=0 waits);
//! TDM_NODISPLAY=1 receives and decodes only, printing statistics.
//!
//! tdm-rx --idle shows the idle screen instead: backgrounds and tdm's text
//! layer, on the GPU (idle.rs).
//!
//! Statistics, every 5 s, go to stderr and /tmp/tdm-rx.log. With a sender
//! that answers clock probes (see clock.rs) they include end-to-end
//! latency: capture on the sender to the page flip here, split into
//! capture->arrival (sender, encode, network), arrival->decoded and
//! decoded->on screen.

#[allow(dead_code, unused_imports, non_upper_case_globals, non_camel_case_types, non_snake_case, clippy::all)]
mod av {
    include!("av_ffmpeg6.rs");
}
mod clock;
mod cursor;
mod decode;
mod display;
mod idle;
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

struct Decoded {
    pic: decode::Picture,
    arrival: Instant,
    decoded: Instant,
    ts: u32,
}

/// The newest decoded picture of each stream.
struct Latest {
    slots: Mutex<Vec<Option<Decoded>>>,
    ready: Condvar,
}

/// True when every stream has a picture of the same frame. A picture
/// overtaken by a newer one in another stream is dropped: its partner
/// will not come.
fn complete(slots: &mut [Option<Decoded>]) -> bool {
    if slots.iter().any(|s| s.is_none()) {
        return false;
    }
    let newest = slots.iter().flatten().map(|d| d.ts).fold(slots[0].as_ref().unwrap().ts, |a, t| {
        if (t.wrapping_sub(a) as i32) > 0 { t } else { a }
    });
    for s in slots.iter_mut() {
        if s.as_ref().is_some_and(|d| d.ts != newest) {
            *s = None;
        }
    }
    slots.iter().all(|s| s.is_some())
}

static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);

fn log(line: &str) {
    eprintln!("{line}");
    if let Some(f) = LOG.lock().unwrap().as_mut() {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

/// Sums of the latency breakdown, in microseconds.
#[derive(Default)]
struct Breakdown {
    n: i64,
    network: i64,
    decode: i64,
    display: i64,
    total: i64,
}

impl Breakdown {
    fn add(&mut self, capture: i64, arrival: i64, decoded: i64, glass: i64) {
        self.n += 1;
        self.network += arrival - capture;
        self.decode += decoded - arrival;
        self.display += glass - decoded;
        self.total += glass - capture;
    }

    fn describe(&self, clock: &clock::Clock) -> String {
        if self.n == 0 {
            return "no clock sync with the sender".into();
        }
        let ms = |v: i64| v as f64 / self.n as f64 / 1e3;
        format!(
            "end to end {:.1} ms = capture->arrival {:.1} + arrival->decoded {:.1} + decoded->screen {:.1} (rtt {:.2} ms)",
            ms(self.total),
            ms(self.network),
            ms(self.decode),
            ms(self.display),
            clock.rtt_ms()
        )
    }
}

/// UDP socket with a receive buffer large enough for keyframe bursts.
fn video_socket(port: u16) -> std::io::Result<UdpSocket> {
    let s = match std::env::var("VIDEO_FD").ok().and_then(|v| v.parse::<i32>().ok()) {
        // SAFETY: tdm passes this descriptor, a bound UDP socket, to this
        // process alone.
        Some(fd) => unsafe { <UdpSocket as std::os::fd::FromRawFd>::from_raw_fd(fd) },
        None => UdpSocket::bind(("0.0.0.0", port))?,
    };
    tune_socket(s)
}

fn tune_socket(s: UdpSocket) -> std::io::Result<UdpSocket> {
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

fn decoder(
    mut dec: decode::Decoder,
    rx: mpsc::Receiver<rtp::AccessUnit>,
    latest: Arc<Latest>,
    k: usize,
    stats: Arc<Stats>,
) {
    while !QUIT.load(Ordering::Relaxed) {
        let Ok(au) = rx.recv_timeout(Duration::from_millis(100)) else { continue };
        let t0 = Instant::now();
        if let Some(pic) = dec.decode(&au.data) {
            stats.decoded.fetch_add(1, Ordering::Relaxed);
            stats.decode_us.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            // Only the newest picture waits for the display.
            latest.slots.lock().unwrap()[k] = Some(Decoded { pic, arrival: au.arrival, decoded: Instant::now(), ts: au.ts });
            latest.ready.notify_one();
        }
    }
}

fn run() -> Result<(), String> {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    if std::env::args().any(|a| a == "--idle") {
        let card = Arc::new(display::open_card()?);
        let out = display::pick_output(&card)?;
        // Flips wait for the panel's refresh: smooth motion, no tearing.
        let mut disp = display::Display::new(card, out, false)?;
        return idle::run(&mut disp, &QUIT);
    }
    let port: u16 = env("PORT", 5000);
    let hevc = std::env::var("CODEC").is_ok_and(|c| c == "hevc");
    // Immediate flips by default: measured, they cut the display stage from
    // 13-18 ms to about 4.5 ms with no visible tearing on this panel.
    let tearing = !std::env::var("TDM_TEARING").is_ok_and(|v| v == "0");
    let sender: Option<std::net::IpAddr> = std::env::var("SENDER").ok().and_then(|s| s.parse().ok());

    if std::env::var("TDM_NODISPLAY").is_ok_and(|v| v == "1") {
        return run_nodisplay(port, hevc, sender);
    }
    *LOG.lock().unwrap() = std::fs::File::create("/tmp/tdm-rx.log").ok();
    let clock = Arc::new(clock::Clock::new());
    if let Some(ip) = sender {
        let c = clock.clone();
        std::thread::spawn(move || c.run(SocketAddr::new(ip, port - 5), &QUIT));
    }
    let card = Arc::new(display::open_card()?);
    let out = display::pick_output(&card)?;
    let mut disp = display::Display::new(card.clone(), out, tearing)?;
    let (mw, mh) = disp.mode_size();
    let stream = (env("W", mw as u32), env("H", mh as u32));

    let streams: usize = if env("TILES", 1u32) == 2 { 2 } else { 1 };
    let keys = Arc::new(KeyRequests {
        sock: UdpSocket::bind("0.0.0.0:0").ok(),
        to: sender.map(|ip| SocketAddr::new(ip, port - 2)),
        last: Mutex::new(None),
    });
    let stats: Vec<Arc<Stats>> = (0..streams).map(|_| Arc::new(Stats::default())).collect();
    let latest = Arc::new(Latest { slots: Mutex::new((0..streams).map(|_| None).collect()), ready: Condvar::new() });

    let mut threads = Vec::new();
    for (k, st) in stats.iter().enumerate() {
        let (tx, rx) = mpsc::channel();
        let p = port + k as u16;
        let sock = if k == 0 { video_socket(p) } else { UdpSocket::bind(("0.0.0.0", p)).and_then(tune_socket) }
            .map_err(|e| format!("UDP {p}: {e}"))?;
        let dec = decode::Decoder::new(hevc, 4)?;
        let (keys, st2) = (keys.clone(), st.clone());
        threads.push(std::thread::spawn(move || network(sock, hevc, tx, keys, st2)));
        let (latest, st2) = (latest.clone(), st.clone());
        threads.push(std::thread::spawn(move || decoder(dec, rx, latest, k, st2)));
    }
    if streams > 1 {
        log(&format!("tdm-rx: {streams} streams side by side, on UDP {port}-{}", port + streams as u16 - 1));
    }
    threads.extend([
        {
            let c = cursor::CursorThread {
                card: card.clone(),
                tiles: disp.tiles(),
                mode: (mw, mh),
                stream,
                port: port - 3,
                mode_set: disp.mode_set.clone(),
                quit: &QUIT,
            };
            std::thread::spawn(move || {
                if let Err(e) = c.run() {
                    log(&format!("tdm-rx: no hardware cursor: {e}"));
                }
            })
        },
    ]);

    keys.send();
    let mut last_picture = Instant::now();
    let (mut t0, mut shown, mut draw) = (Instant::now(), 0u32, Duration::ZERO);
    let mut br = Breakdown::default();
    while !QUIT.load(Ordering::Relaxed) {
        let next: Option<Vec<Decoded>> = {
            let slots = latest.slots.lock().unwrap();
            let (mut slots, _) =
                latest.ready.wait_timeout_while(slots, Duration::from_millis(100), |s| !complete(s)).unwrap();
            complete(&mut slots).then(|| slots.iter_mut().map(|s| s.take().unwrap()).collect())
        };
        // Nothing for a second: the start was missed or a keyframe lost.
        if next.is_none() && last_picture.elapsed() > Duration::from_secs(1) {
            keys.send();
        }
        if let Some(set) = next {
            last_picture = Instant::now();
            let t = Instant::now();
            let pics: Vec<&decode::Picture> = set.iter().map(|d| &d.pic).collect();
            disp.draw(&pics);
            draw += t.elapsed();
            disp.present(&QUIT)?;
            let glass = clock.us(Instant::now());
            // The frame is complete when its last half arrived and decoded.
            let arrival = set.iter().map(|d| d.arrival).max().unwrap();
            let decoded = set.iter().map(|d| d.decoded).max().unwrap();
            if let Some(capture) = clock.capture_us(set[0].ts) {
                br.add(capture, clock.us(arrival), clock.us(decoded), glass);
            }
            shown += 1;
        }
        let secs = t0.elapsed().as_secs_f64();
        if secs >= 5.0 {
            // Per stream: frames received and decoded, decoding time.
            let per: Vec<(u32, u32, f64, u32, u32)> = stats
                .iter()
                .map(|s| {
                    let dec = s.decoded.swap(0, Ordering::Relaxed);
                    let us = s.decode_us.swap(0, Ordering::Relaxed);
                    (
                        s.received.swap(0, Ordering::Relaxed),
                        dec,
                        us as f64 / 1e3 / dec.max(1) as f64,
                        s.dropped.swap(0, Ordering::Relaxed),
                        s.lost_packets.load(Ordering::Relaxed),
                    )
                })
                .collect();
            let ms: Vec<String> = per.iter().map(|p| format!("{:.1}", p.2)).collect();
            log(&format!(
                "tdm-rx: {:.1} fps received, {:.1} decoded ({} ms), {:.1} shown (upload+draw {:.1} ms), \
                 {} dropped, {} packets lost; {}",
                per[0].0 as f64 / secs,
                per[0].1 as f64 / secs,
                ms.join(" / "),
                shown as f64 / secs,
                draw.as_secs_f64() * 1e3 / shown.max(1) as f64,
                per.iter().map(|p| p.3).sum::<u32>(),
                per.iter().map(|p| p.4).sum::<u32>(),
                br.describe(&clock)
            ));
            (t0, shown, draw) = (Instant::now(), 0, Duration::ZERO);
            br = Breakdown::default();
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
    let latest = Arc::new(Latest { slots: Mutex::new(vec![None]), ready: Condvar::new() });
    let (tx, rx) = mpsc::channel();
    let sock = video_socket(port).map_err(|e| format!("UDP {port}: {e}"))?;
    let dec = decode::Decoder::new(hevc, 4)?;
    let (k, st) = (keys.clone(), stats.clone());
    let net = std::thread::spawn(move || network(sock, hevc, tx, k, st));
    let (l, st) = (latest.clone(), stats.clone());
    let dt = std::thread::spawn(move || decoder(dec, rx, l, 0, st));
    keys.send();
    let (mut t0, mut lat, mut n, mut first) = (Instant::now(), Duration::ZERO, 0u32, true);
    while !QUIT.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(5));
        if let Some(d) = latest.slots.lock().unwrap()[0].take() {
            lat += d.arrival.elapsed();
            n += 1;
            if first {
                let f = d.pic.frame();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn pic(ts: u32) -> Option<Decoded> {
        let now = Instant::now();
        Some(Decoded { pic: decode::Picture(std::ptr::null_mut()), arrival: now, decoded: now, ts })
    }

    #[test]
    fn halves_pair_by_timestamp() {
        let mut s = vec![pic(100), None];
        assert!(!complete(&mut s));
        assert!(s[0].is_some(), "a lone half waits for its partner");
        s[1] = pic(100);
        assert!(complete(&mut s));
    }

    #[test]
    fn an_overtaken_half_is_dropped() {
        let mut s = vec![pic(100), pic(1600)];
        assert!(!complete(&mut s));
        assert!(s[0].is_none() && s[1].as_ref().unwrap().ts == 1600);
    }

    #[test]
    fn timestamps_wrap() {
        let mut s = vec![pic(u32::MAX - 500), pic(1000)];
        assert!(!complete(&mut s));
        assert!(s[0].is_none() && s[1].is_some(), "1000 is after the wrap, so newer");
    }
}
