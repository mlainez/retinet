// SPDX-License-Identifier: MIT
//! The ACPI power buttons' input devices (the iMac has two, PNP0C0C and
//! LNXPWRBN; either may report the press).

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const EV_KEY: u16 = 0x01;
const KEY_POWER: u16 = 116;

/// EVIOCGNAME(len): _IOC(_IOC_READ, 'E', 0x06, len).
fn eviocgname(len: usize) -> libc::c_ulong {
    (2 << 30 | (len as libc::c_ulong) << 16 | (b'E' as libc::c_ulong) << 8 | 0x06) as libc::c_ulong
}

pub fn buttons() -> Vec<File> {
    let mut found = Vec::new();
    for i in 0..32 {
        let path = format!("/dev/input/event{i}");
        let Ok(f) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path) else {
            continue;
        };
        let mut name = [0u8; 64];
        // SAFETY: the kernel writes at most name.len() - 1 bytes.
        let r = unsafe { libc::ioctl(f.as_raw_fd(), eviocgname(name.len() - 1) as _, name.as_mut_ptr()) };
        let name = String::from_utf8_lossy(&name);
        if r >= 0 && name.contains("Power Button") {
            eprintln!("tdm: power button {path}");
            found.push(f);
        }
    }
    found
}

/// Reads the waiting events; true when one was a press of the power key.
pub fn pressed(mut f: &File) -> bool {
    // struct input_event: timeval (16 bytes on 64-bit), type, code, value.
    const SIZE: usize = 24;
    let mut buf = [0u8; SIZE * 16];
    let mut pressed = false;
    while let Ok(n) = f.read(&mut buf) {
        if n == 0 {
            break;
        }
        for ev in buf[..n].as_chunks::<SIZE>().0 {
            let ty = u16::from_ne_bytes([ev[16], ev[17]]);
            let code = u16::from_ne_bytes([ev[18], ev[19]]);
            let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
            pressed |= ty == EV_KEY && code == KEY_POWER && value == 1;
        }
    }
    pressed
}
