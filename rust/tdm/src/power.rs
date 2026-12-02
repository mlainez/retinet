// SPDX-License-Identifier: MIT
//! Input devices: the ACPI power buttons (the iMac has two, PNP0C0C and
//! LNXPWRBN; either may report the press), and the keyboards, trackpads
//! and mice that wake the screen.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;
const KEY_POWER: u16 = 116;
/// struct input_event: timeval (16 bytes on 64-bit), type, code, value.
const EVENT_SIZE: usize = 24;

/// EVIOCGNAME(len): _IOC(_IOC_READ, 'E', 0x06, len).
fn eviocgname(len: usize) -> libc::c_ulong {
    (2 << 30 | (len as libc::c_ulong) << 16 | (b'E' as libc::c_ulong) << 8 | 0x06) as libc::c_ulong
}

/// The input devices, each with its name.
fn devices() -> Vec<(File, String, String)> {
    let mut found = Vec::new();
    for i in 0..32 {
        let path = format!("/dev/input/event{i}");
        let Ok(f) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) else {
            continue;
        };
        let mut name = [0u8; 64];
        // SAFETY: the kernel writes at most name.len() - 1 bytes.
        let r = unsafe { libc::ioctl(f.as_raw_fd(), eviocgname(name.len() - 1) as _, name.as_mut_ptr()) };
        if r >= 0 {
            let name = String::from_utf8_lossy(&name).trim_end_matches('\0').to_string();
            found.push((f, path, name));
        }
    }
    found
}

pub fn buttons() -> Vec<File> {
    devices()
        .into_iter()
        .filter(|(_, path, name)| {
            let power = name.contains("Power Button");
            if power {
                eprintln!("tdm: power button {path}");
            }
            power
        })
        .map(|(f, _, _)| f)
        .collect()
}

/// Keyboards, trackpads, mice: every input device but the power buttons
/// and the ACPI video bus (whose brightness keys tdm itself may trigger).
pub fn inputs() -> Vec<File> {
    devices()
        .into_iter()
        .filter(|(_, _, name)| !name.contains("Power Button") && !name.contains("Video Bus"))
        .map(|(f, _, _)| f)
        .collect()
}

/// Reads the waiting events: whether one was a press of the power key, and
/// whether one was a key press, a movement or a touch.
fn read(mut f: &File) -> (bool, bool) {
    let mut buf = [0u8; EVENT_SIZE * 16];
    let (mut power, mut activity) = (false, false);
    while let Ok(n) = f.read(&mut buf) {
        if n == 0 {
            break;
        }
        for ev in buf[..n].as_chunks::<EVENT_SIZE>().0 {
            let ty = u16::from_ne_bytes([ev[16], ev[17]]);
            let code = u16::from_ne_bytes([ev[18], ev[19]]);
            let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
            power |= ty == EV_KEY && code == KEY_POWER && value == 1;
            activity |= (ty == EV_KEY && value == 1) || ty == EV_REL || ty == EV_ABS;
        }
    }
    (power, activity)
}

/// Reads the waiting events; true when one was a press of the power key.
pub fn pressed(f: &File) -> bool {
    read(f).0
}

/// Reads the waiting events; true when one was a key press, a movement or
/// a touch.
pub fn activity(f: &File) -> bool {
    read(f).1
}
