// SPDX-License-Identifier: MIT
//! tdm: the iMac's supervisor.
//!
//! While no sender is present it owns the display and shows a full-screen
//! "No signal" slate with the iMac's IP address. tdm-send emits a heartbeat
//! on UDP port 4999 while streaming; when heartbeats arrive tdm drops DRM
//! master and starts the video receiver; when they stop for 1.5 s, or the
//! receiver exits, it takes the display back.
//!
//! Every second it broadcasts "TDM-HERE <ip>" to UDP port 4996, idle or
//! streaming, so senders on the LAN can find the iMac and notice when it is
//! gone.
//!
//! AirPlay: while no sender streams, tdm-airplay (UxPlay) runs as a child and
//! the iMac appears in iPhones' Screen Mirroring list. While a client
//! mirrors, /run/tdm-airplay.mirroring exists and tdm hands the display to a
//! second tdm-rx, which reads the forwarded H.264 from a socket tdm bound
//! before the mirroring began, so the first keyframe waits there for it. A
//! sender arriving stops AirPlay; it comes back once the sender is gone.
//!
//! Brightness: a heartbeat ending in " b=<percent>" sets the panel's
//! backlight; the level from boot comes back when the sender is gone.
//! " v=1" makes the receiver's flips wait for the panel's refresh; a change
//! restarts the receiver.
//!
//! Backgrounds: the JPEGs in the stick's backgrounds folder are shown,
//! darkened, behind the slate and "Now playing", a new one every
//! BACKGROUND_SECONDS (retinet.conf; default 30). The GPU draws them, drifting
//! and crossfading (tdm-rx --idle), under a text layer tdm writes; should it
//! fail, tdm draws the same screens itself, still.
//!
//! AirPlay audio: while a client plays audio only (the iMac as a speaker),
//! /run/tdm-airplay.playing exists and tdm shows "Now playing" with the
//! cover art and track UxPlay writes to /run/tdm-airplay.
//!
//! Power button: a press stops the receivers, releases what tdm-share lends
//! the sender and powers the iMac off.
//!
//! Screen sleep: after SCREEN_SLEEP minutes (retinet.conf; default 10, 0
//! never) with nothing to show and no key, touch or movement on the iMac's
//! own keyboard, trackpad or mouse, the panel goes off. A sender, AirPlay
//! or any input lights it again.
//!
//!   tdm                        run on the console (needs DRM master)
//!   tdm --render out.ppm WxH   render the slate to a file and exit
//!   tdm --render out.ppm WxH DIR   render "Now playing" from DIR/metadata
//!                                  and DIR/cover instead

mod backlight;
mod children;
mod kms;
mod net;
mod power;
mod slate;

use children::{AIRPLAY_DIR, AIRPLAY_STATE, AUDIO_STATE};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BEACON_MS: i64 = 1000;
const SIGNAL_LOST_MS: i64 = 1500;
const RX_RESTART_BACKOFF_MS: i64 = 2000;
const AIRPLAY_RESTART_MS: i64 = 5000;
const OFF_FILE: &str = "/run/tdm.off"; // tdm-off: the display is free for manual tests
/// After the GPU idle screen fails, tdm draws it itself this long.
const IDLE_RETRY_MS: i64 = 60_000;
const SETTINGS: &str = "/run/retinet-stick/retinet.conf";
const SCREEN_SLEEP_MIN: i64 = 10;
/// Input devices are looked for again this often (USB ones come and go).
const INPUT_RESCAN_MS: i64 = 30_000;
const SETTINGS_RELOAD_MS: i64 = 30_000;

const BACKGROUNDS: &str = "/run/retinet-stick/backgrounds";
const BACKGROUND_SECS: i64 = 30;

/// A number from retinet.conf ("KEY=N").
fn setting(key: &str, default: i64) -> i64 {
    std::fs::read_to_string(SETTINGS)
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                let v = l.trim().strip_prefix(key)?.strip_prefix('=')?;
                v.trim().trim_matches('"').parse::<i64>().ok()
            })
        })
        .unwrap_or(default)
        .max(0)
}

/// A number of minutes from retinet.conf, in milliseconds.
fn minutes_setting(key: &str, default: i64) -> i64 {
    setting(key, default) * 60_000
}

/// A number of seconds from retinet.conf, in milliseconds.
fn seconds_setting(key: &str, default: i64) -> i64 {
    setting(key, default) * 1000
}

/// SCREEN_SLEEP from retinet.conf, in milliseconds; 0: never.
fn screen_sleep_ms() -> i64 {
    minutes_setting("SCREEN_SLEEP", SCREEN_SLEEP_MIN)
}

/// The JPEGs in the stick's backgrounds folder, by name.
fn background_files() -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(BACKGROUNDS)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
        })
        .collect();
    v.sort();
    v
}

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::Relaxed);
}

#[derive(PartialEq, Clone, Copy)]
enum Live {
    Idle,
    Sender,
    AirPlay,
}

fn render(args: &[String]) -> Result<(), String> {
    let fonts = slate::Fonts::load()?;
    let (w, h) = args[1].split_once('x').ok_or("size: WxH")?;
    let (w, h): (i32, i32) = (w.parse().map_err(|_| "width")?, h.parse().map_err(|_| "height")?);
    let mut c = slate::Canvas::new(w, h);
    if let Ok(bg) = std::env::var("TDM_BACKGROUND") {
        let img = std::fs::read(&bg).ok().and_then(|b| slate::decode_jpeg(&b)).ok_or("TDM_BACKGROUND: not a JPEG")?;
        c.backdrop = Some(slate::backdrop(&img, w, h));
    }
    match args.get(2) {
        Some(dir) => {
            let dir = Path::new(dir);
            let mut np = slate::NowPlaying::default();
            np.parse_metadata(&std::fs::read_to_string(dir.join("metadata")).unwrap_or_default());
            np.cover = std::fs::read(dir.join("cover")).ok().and_then(|b| slate::decode_jpeg(&b));
            slate::render_now_playing(&mut c, &fonts, &np);
        }
        None => {
            let ip = std::env::var("TDM_IP").unwrap_or_else(|_| "10.42.0.1".into());
            slate::render_slate(&mut c, &fonts, Some(&ip));
        }
    }
    std::fs::write(&args[0], c.ppm()).map_err(|e| e.to_string())
}

/// poll(2) on the heartbeat socket and the power buttons; returns which are
/// readable, in that order.
fn wait(fds: &[i32], timeout_ms: i32) -> Vec<bool> {
    let mut p: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    // SAFETY: p is a valid array of pollfd for the duration of the call.
    unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, timeout_ms) };
    p.iter().map(|x| x.revents & libc::POLLIN != 0).collect()
}

/// The track text and the cover file's size and time: what changes when
/// the track or its cover does.
fn now_playing_key() -> (String, Option<(u64, std::time::SystemTime)>) {
    let dir = Path::new(AIRPLAY_DIR);
    let text = std::fs::read_to_string(dir.join("metadata")).unwrap_or_default();
    let cover = std::fs::metadata(dir.join("cover")).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
    (text, cover)
}

/// The idle screen's text layer, replaced whole (written aside, then
/// renamed), so the renderer never reads half of one.
fn write_layer(c: &slate::Canvas) -> std::io::Result<()> {
    let path = Path::new(children::IDLE_LAYER);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, c.layer())?;
    std::fs::rename(&tmp, path)
}

fn load_now_playing() -> slate::NowPlaying {
    let dir = Path::new(AIRPLAY_DIR);
    let mut np = slate::NowPlaying::default();
    np.parse_metadata(&std::fs::read_to_string(dir.join("metadata")).unwrap_or_default());
    np.cover = std::fs::read(dir.join("cover")).ok().and_then(|b| slate::decode_jpeg(&b));
    np
}

fn run() -> Result<(), String> {
    let fonts = slate::Fonts::load()?;
    while Path::new(OFF_FILE).exists() {
        std::thread::sleep(Duration::from_secs(1));
    }
    let mut display = match kms::Display::new() {
        Ok(d) => d,
        Err(e) => {
            std::thread::sleep(Duration::from_secs(2)); // init respawns tdm: no busy loop
            return Err(e);
        }
    };
    let net = net::Net::new().map_err(|e| format!("heartbeat socket: {e}"))?;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    let start = Instant::now();
    let now = || start.elapsed().as_millis() as i64;
    let mut hb = net::Heartbeat::default();
    let mut shown: Option<Option<std::net::Ipv4Addr>> = None; // address on the slate
    let mut shared_with: Option<std::net::Ipv4Addr> = None;
    let (mut last_hb, mut last_beacon) = (None::<i64>, i64::MIN / 2);
    let mut rx_stopped_at = -RX_RESTART_BACKOFF_MS;
    let mut air_stopped_at = -AIRPLAY_RESTART_MS;
    let mut live = Live::Idle;
    let mut rx: Option<Child> = None;
    let mut rx_vsync = false; // the receiver's flip mode, from the heartbeat
    let mut air: Option<Child> = None;

    let mut backlight = backlight::Backlight::find();
    let buttons = power::buttons();
    let air_sock = net::airplay_socket().map_err(|e| eprintln!("tdm: AirPlay socket: {e}")).ok();
    let mut air_off = air_sock.is_none(); // AirPlay disabled, not installed or no socket
    children::clear_airplay_state();
    children::share("stop", None);

    let mut inputs = power::inputs();
    let mut inputs_at = 0i64;
    let mut sleep_ms = screen_sleep_ms();
    let mut settings_at = 0i64;
    let mut last_activity = 0i64;
    let mut asleep = false;
    // Background: the next to show, and when the current one went up.
    let mut bg_next = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as usize);
    let mut bg_at: Option<i64> = None;
    let mut bg_every = seconds_setting("BACKGROUND_SECONDS", BACKGROUND_SECS);
    // What the "Now playing" screen shows (see now_playing_key).
    let mut np_key: Option<(String, Option<(u64, std::time::SystemTime)>)> = None;
    // The GPU idle screen, and what its text layer shows.
    let mut idle: Option<Child> = None;
    let mut idle_failed_at = -IDLE_RETRY_MS;
    let mut layer_key: Option<String> = None;

    loop {
        let mut fds = vec![net.fd()];
        fds.extend(buttons.iter().map(std::os::fd::AsRawFd::as_raw_fd));
        fds.extend(inputs.iter().map(std::os::fd::AsRawFd::as_raw_fd));
        let ready = wait(&fds, if live != Live::Idle || air.is_some() { 250 } else { 1000 });
        // Every ready device is read, so none stays ready.
        let read: Vec<bool> = inputs
            .iter()
            .zip(&ready[1 + buttons.len()..])
            .filter(|(_, &r)| r)
            .map(|(f, _)| power::activity(f))
            .collect();
        let touched = read.contains(&true);

        if QUIT.load(Ordering::Relaxed) {
            if let Some(c) = idle.as_mut() {
                children::stop(c);
            }
            if let Some(c) = rx.as_mut() {
                children::stop(c);
            }
            if let Some(c) = air.as_mut() {
                children::stop(c);
            }
            children::clear_airplay_state();
            return Ok(());
        }

        if buttons.iter().zip(&ready[1..]).any(|(b, &r)| r && power::pressed(b)) {
            eprintln!("tdm: power button, powering off");
            if let Some(mut c) = idle.take() {
                children::stop(&mut c);
            }
            if let Some(c) = rx.as_mut() {
                children::stop(c);
            }
            if let Some(c) = air.as_mut() {
                children::stop(c);
            }
            children::clear_airplay_state();
            display.take_back();
            display.show(&fonts, None, Some("Shutting down…"));
            if let Some(b) = backlight.as_mut() {
                b.set(None);
            }
            children::share("stop", None);
            if !std::process::Command::new("poweroff").status().is_ok_and(|s| s.success()) {
                eprintln!("tdm: poweroff failed");
            }
            loop {
                std::thread::sleep(Duration::from_secs(60)); // init stops everything
            }
        }

        let t = now();
        if t - inputs_at >= INPUT_RESCAN_MS {
            inputs = power::inputs();
            inputs_at = t;
        }
        if t - settings_at >= SETTINGS_RELOAD_MS {
            sleep_ms = screen_sleep_ms();
            bg_every = seconds_setting("BACKGROUND_SECONDS", BACKGROUND_SECS);
            settings_at = t;
        }
        if ready[0] && net.drain(&mut hb) {
            last_hb = Some(t);
        }
        let signal_present = last_hb.is_some_and(|l| t - l < SIGNAL_LOST_MS);

        if t - last_beacon >= BEACON_MS {
            if let Some(ip) = net::current_ip() {
                net.beacon(ip, display.panel_size());
            }
            last_beacon = t;
        }

        if let Some(b) = backlight.as_mut() {
            if asleep {
                b.off();
            } else {
                b.set(if signal_present { hb.bright } else { None });
            }
        }

        if signal_present && shared_with != hb.sender {
            let ip = hb.sender.map(|s| s.to_string());
            children::share("start", ip.as_deref());
            shared_with = hb.sender;
        } else if !signal_present && shared_with.is_some() {
            children::share("stop", None);
            shared_with = None;
        }

        // A sender takes the display from AirPlay.
        if signal_present {
            if let Some(mut c) = air.take() {
                eprintln!("tdm: sender present, stopping AirPlay");
                if live == Live::AirPlay {
                    if let Some(mut r) = rx.take() {
                        children::stop(&mut r);
                    }
                    live = Live::Idle;
                    display.take_back();
                }
                children::stop(&mut c);
                children::clear_airplay_state();
                air_stopped_at = t;
            }
        }
        if let Some(status) = air.as_mut().and_then(|c| c.try_wait().ok().flatten()) {
            air = None;
            air_stopped_at = t;
            children::clear_airplay_state();
            // 0: AIRPLAY=no; 127: not installed.
            if matches!(status.code(), Some(0) | Some(127)) {
                air_off = true;
            }
            eprintln!("tdm: tdm-airplay exited ({status}){}", if air_off { ", AirPlay off" } else { "" });
        }
        let mirroring = air.is_some() && Path::new(AIRPLAY_STATE).exists();
        let playing = air.is_some() && !mirroring && Path::new(AUDIO_STATE).exists();

        // Anything to show, or a hand on the iMac: the screen stays (or
        // comes back) on.
        if touched || signal_present || mirroring || playing || live != Live::Idle {
            last_activity = t;
            if asleep {
                eprintln!("tdm: waking the screen");
                asleep = false;
                shown = None;
                if let Some(b) = backlight.as_mut() {
                    b.set(if signal_present { hb.bright } else { None });
                }
            }
        }

        if live != Live::Idle {
            let exited = rx.as_mut().is_none_or(|c| matches!(c.try_wait(), Ok(Some(_))));
            let over = if live == Live::Sender { !signal_present } else { !mirroring };
            let restyle = live == Live::Sender && signal_present && hb.vsync != rx_vsync;
            if over || exited || restyle {
                let why = if exited {
                    "receiver exited"
                } else if restyle {
                    "flip mode changed"
                } else if live == Live::Sender {
                    "signal lost"
                } else {
                    "AirPlay mirroring ended"
                };
                eprintln!("tdm: {why}, back to the slate");
                if let Some(mut c) = rx.take() {
                    if !exited {
                        children::stop(&mut c);
                    }
                }
                live = Live::Idle;
                // A changed flip mode restarts the receiver at once.
                rx_stopped_at = if restyle { t - RX_RESTART_BACKOFF_MS } else { t };
                display.take_back();
                shown = None;
                if restyle {
                    continue;
                }
            }
        } else if signal_present && t - rx_stopped_at >= RX_RESTART_BACKOFF_MS {
            eprintln!("tdm: signal, starting receiver");
            if let Some(mut c) = idle.take() {
                children::stop(&mut c);
            }
            display.release();
            match children::start_receiver(&hb) {
                Ok(c) => {
                    rx = Some(c);
                    rx_vsync = hb.vsync;
                    live = Live::Sender;
                }
                Err(e) => {
                    eprintln!("tdm: receiver: {e}");
                    display.take_back();
                    rx_stopped_at = t;
                }
            }
            continue;
        } else if mirroring && t - rx_stopped_at >= RX_RESTART_BACKOFF_MS {
            if let Some(sock) = air_sock.as_ref() {
                eprintln!("tdm: AirPlay mirroring, starting receiver");
                if let Some(mut c) = idle.take() {
                    children::stop(&mut c);
                }
                display.release();
                match children::start_airplay_receiver(sock) {
                    Ok(c) => {
                        rx = Some(c);
                        live = Live::AirPlay;
                    }
                    Err(e) => {
                        eprintln!("tdm: AirPlay receiver: {e}");
                        display.take_back();
                        rx_stopped_at = t;
                    }
                }
                continue;
            }
        }

        if live == Live::Idle && !mirroring {
            if let Some(s) = air_sock.as_ref() {
                net::drain(s);
            }
        }
        if live == Live::Idle && !signal_present && air.is_none() && !air_off && t - air_stopped_at >= AIRPLAY_RESTART_MS
        {
            match children::start_airplay() {
                Ok(c) => air = Some(c),
                Err(e) => {
                    eprintln!("tdm: tdm-airplay: {e}, AirPlay off");
                    air_off = true;
                }
            }
        }

        if live == Live::Idle && Path::new(OFF_FILE).exists() {
            eprintln!("tdm: disabled by {OFF_FILE}");
            if let Some(mut c) = idle.take() {
                children::stop(&mut c);
            }
            if let Some(mut c) = air.take() {
                children::stop(&mut c);
            }
            children::clear_airplay_state();
            children::share("stop", None);
            return Ok(());
        }

        if live == Live::Idle && !asleep && sleep_ms > 0 && t - last_activity >= sleep_ms {
            eprintln!("tdm: nothing to show for {} min, the screen sleeps", sleep_ms / 60_000);
            if let Some(mut c) = idle.take() {
                children::stop(&mut c);
            }
            display.take_back();
            display.sleep();
            if let Some(b) = backlight.as_mut() {
                b.off();
            }
            asleep = true;
        }

        // The idle screen on the GPU: its text layer, then the renderer.
        if live == Live::Idle && !asleep {
            if let Some(c) = idle.as_mut() {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    eprintln!("tdm: the GPU idle screen stopped; tdm draws it for a while");
                    idle = None;
                    idle_failed_at = t;
                    display.take_back();
                    shown = None;
                    np_key = None;
                }
            }
            if idle.is_some() || t - idle_failed_at >= IDLE_RETRY_MS {
                // Over pictures, a transparent layer; without, the gradient.
                let photos = !background_files().is_empty();
                let ip = net::current_ip();
                let key = format!("{photos} {playing} {ip:?} {:?}", playing.then(now_playing_key));
                if layer_key.as_ref() != Some(&key) {
                    let (w, h) = display.panel_size().unwrap_or((3840, 2160));
                    let mut c = slate::Canvas::new(w, h);
                    c.transparent = photos;
                    if playing {
                        slate::render_now_playing(&mut c, &fonts, &load_now_playing());
                    } else {
                        slate::render_slate(&mut c, &fonts, ip.map(|i| i.to_string()).as_deref());
                    }
                    match write_layer(&c) {
                        Ok(()) => layer_key = Some(key),
                        Err(e) => eprintln!("tdm: idle layer: {e}"),
                    }
                }
                if idle.is_none() && layer_key.is_some() {
                    display.release();
                    match children::start_idle(BACKGROUNDS, bg_every / 1000) {
                        Ok(c) => idle = Some(c),
                        Err(e) => {
                            eprintln!("tdm: GPU idle screen: {e}");
                            idle_failed_at = t;
                            display.take_back();
                            shown = None;
                        }
                    }
                }
            }
        }

        // tdm draws the idle screen itself, still, while the GPU does not.
        if live == Live::Idle && !asleep && idle.is_none() && bg_at.is_none_or(|a| bg_every > 0 && t - a >= bg_every) {
            let files = background_files();
            let img = (0..files.len()).find_map(|i| {
                let f = &files[(bg_next + i) % files.len()];
                let img = std::fs::read(f).ok().and_then(|b| slate::decode_jpeg(&b));
                if img.is_some() {
                    bg_next = (bg_next + i + 1) % files.len();
                } else {
                    eprintln!("tdm: background {}: not a JPEG it can read", f.display());
                }
                img
            });
            display.set_background(img.as_ref());
            bg_at = Some(now());
            shown = None;
            np_key = None;
        }

        if live == Live::Idle && !asleep && idle.is_none() && playing {
            let key = now_playing_key();
            if np_key.as_ref() != Some(&key) {
                let np = load_now_playing();
                display.paint(|c| slate::render_now_playing(c, &fonts, &np));
                np_key = Some(key);
                shown = None;
            }
        } else if live == Live::Idle && !asleep && idle.is_none() {
            np_key = None;
            let ip = net::current_ip();
            if shown != Some(ip) {
                let text = ip.map(|i| i.to_string());
                display.show(&fonts, text.as_deref(), None);
                shown = Some(ip);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = if (3..=4).contains(&args.len()) && args[0] == "--render" { render(&args[1..]) } else { run() };
    if let Err(e) = r {
        eprintln!("tdm: {e}");
        std::process::exit(1);
    }
}
