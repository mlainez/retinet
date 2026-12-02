// SPDX-License-Identifier: MIT
//! The programs tdm runs: the receiver, the AirPlay receiver and tdm-share.

use crate::net::{Heartbeat, AIRPLAY_PORT};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const AIRPLAY_STATE: &str = "/run/tdm-airplay.mirroring";
/// Exists while an AirPlay client plays audio only (the iMac as a speaker).
pub const AUDIO_STATE: &str = "/run/tdm-airplay.playing";
/// UxPlay's cover art ("cover", JPEG) and track text ("metadata").
pub const AIRPLAY_DIR: &str = "/run/tdm-airplay";

/// Forgets AirPlay's state files (UxPlay stopped, or never ran).
pub fn clear_airplay_state() {
    let _ = std::fs::remove_file(AIRPLAY_STATE);
    let _ = std::fs::remove_file(AUDIO_STATE);
}

/// Each child leads its own session, so stop() reaches its whole group
/// (sh -c, and what it runs).
fn own_session(cmd: &mut Command) -> &mut Command {
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    }
}

/// Receiver command for a sender: $TDM_RX, else the first line of
/// /etc/tdm-rx, else tdm-rx; with the heartbeat's settings in W, H, CODEC,
/// TILES, SENDER and TDM_TEARING (which /etc/tdm-rx may still override).
pub fn start_receiver(hb: &Heartbeat) -> std::io::Result<Child> {
    let cmd = std::env::var("TDM_RX").ok().filter(|c| !c.is_empty()).or_else(|| {
        let l = std::fs::read_to_string("/etc/tdm-rx").ok()?.lines().next()?.to_string();
        (!l.is_empty()).then_some(l)
    });
    let mut c = Command::new("/bin/sh");
    c.arg("-c").arg(cmd.as_deref().unwrap_or("exec tdm-rx"));
    if hb.w > 0 && hb.h > 0 {
        c.env("W", hb.w.to_string()).env("H", hb.h.to_string());
    }
    if !hb.codec.is_empty() {
        c.env("CODEC", &hb.codec);
    }
    if hb.tiles > 0 {
        c.env("TILES", hb.tiles.to_string());
    }
    if let Some(s) = hb.sender {
        c.env("SENDER", s.to_string());
    }
    if hb.vsync {
        c.env("TDM_TEARING", "0");
    }
    own_session(&mut c).spawn()
}

/// tdm-rx for AirPlay: H.264 RTP from the socket `video`, passed as fd 3.
/// Flips wait for the panel's refresh: mirroring is mostly video, and its
/// delay (about 150 ms) dwarfs the 10 ms this costs.
pub fn start_airplay_receiver(video: &impl AsRawFd) -> std::io::Result<Child> {
    let fd: RawFd = video.as_raw_fd();
    let mut c = Command::new("tdm-rx");
    c.env("VIDEO_FD", "3").env("CODEC", "h264").env("TDM_TEARING", "0");
    own_session(&mut c);
    // SAFETY: dup2 and fcntl are async-signal-safe.
    unsafe {
        c.pre_exec(move || {
            if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0);
            } else if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    c.spawn()
}

pub fn start_airplay() -> std::io::Result<Child> {
    let mut c = Command::new("tdm-airplay");
    c.env("TDM_AIRPLAY_PORT", AIRPLAY_PORT.to_string())
        .env("UXPLAY_MIRROR_STATE", AIRPLAY_STATE)
        .env("UXPLAY_AUDIO_STATE", AUDIO_STATE)
        .env("TDM_AIRPLAY_DIR", AIRPLAY_DIR);
    own_session(&mut c).spawn()
}

/// tdm's text layer for the idle screen (see write_layer).
pub const IDLE_LAYER: &str = "/run/tdm-idle/overlay";

/// The idle screen on the GPU: tdm-rx --idle, with the backgrounds in
/// `backgrounds`, each shown `secs` seconds (0: one, kept), under the text
/// layer in IDLE_LAYER.
pub fn start_idle(backgrounds: &str, secs: i64) -> std::io::Result<Child> {
    let mut c = Command::new("tdm-rx");
    c.arg("--idle")
        .env("TDM_IDLE_OVERLAY", IDLE_LAYER)
        .env("TDM_BACKGROUNDS", backgrounds)
        .env("TDM_BACKGROUND_SECS", secs.to_string());
    own_session(&mut c).spawn()
}

/// SIGTERM to the child's group, SIGKILL after 2 s.
pub fn stop(child: &mut Child) {
    let pgid = -(child.id() as i32);
    // SAFETY: signals to a process group this process created.
    unsafe { libc::kill(pgid, libc::SIGTERM) };
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe { libc::kill(pgid, libc::SIGKILL) };
    let _ = child.wait();
}

/// Peripheral sharing with the sender: tdm-share start <ip> | stop.
pub fn share(action: &str, ip: Option<&str>) {
    let mut c = Command::new("tdm-share");
    c.arg(action).args(ip).stdin(Stdio::null());
    if let Err(e) = c.status() {
        eprintln!("tdm: tdm-share {action}: {e}");
    }
}
