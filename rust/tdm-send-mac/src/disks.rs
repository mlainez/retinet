// SPDX-License-Identifier: MIT
//! The iMac's disks on the Mac. While a sender streams, the iMac serves its
//! disks, SD card and the stick's settings over SMB to that sender, as guest;
//! these are mounted like any network volume (in /Volumes, shown in Finder),
//! and unmounted when streaming ends.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSMutableDictionary, NSNumber, NSString, NSURL};
use std::ffi::{c_int, c_void, CStr};
use std::net::Ipv4Addr;
use std::process::Command;

#[link(name = "NetFS", kind = "framework")]
unsafe extern "C" {
    fn NetFSMountURLSync(
        url: *const c_void,
        mountpath: *const c_void,
        user: *const c_void,
        passwd: *const c_void,
        open_options: *const c_void,
        mount_options: *const c_void,
        mountpoints: *mut *const c_void,
    ) -> c_int;
}

/// The disk shares the iMac at `ip` offers (`smbutil view`, as guest).
pub fn shares(ip: Ipv4Addr) -> Result<Vec<String>, String> {
    let view = |args: &[&str]| -> Result<String, String> {
        let out = Command::new("/usr/bin/smbutil").args(args).output().map_err(|e| format!("smbutil: {e}"))?;
        if !out.status.success() {
            return Err(format!("listing the iMac's disks: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let text = view(&["view", "-G", "-N", &format!("//{ip}")])
        .or_else(|_| view(&["view", "-N", &format!("//guest@{ip}")]))?;
    Ok(parse_view(&text))
}

/// Rows of `smbutil view` after the dashed line: the name, then the type,
/// separated by two or more spaces (one when the name fills its column).
fn parse_view(text: &str) -> Vec<String> {
    let mut v = Vec::new();
    for line in text.lines().skip_while(|l| !l.starts_with("---")).skip(1) {
        let line = line.trim_end();
        let (name, rest) = match line.find("  ") {
            Some(i) => (line[..i].trim_end(), line[i..].trim_start()),
            None => match line.rsplit_once(' ') {
                Some((n, t)) => (n, t),
                None => continue,
            },
        };
        if rest.split_whitespace().next() == Some("Disk") && !name.is_empty() && !name.ends_with('$') {
            v.push(name.to_string());
        }
    }
    v
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Mounts one share as guest, without asking anything; a soft mount, so
/// the Mac does not hang when the iMac goes away. Returns the mount point.
pub fn mount(ip: Ipv4Addr, share: &str) -> Result<String, String> {
    let url = NSURL::URLWithString(&NSString::from_str(&format!("smb://{ip}/{}", encode(share))))
        .ok_or("bad share URL")?;
    let yes = NSNumber::new_bool(true);
    let open: Retained<NSMutableDictionary<NSString, AnyObject>> = NSMutableDictionary::new();
    let mnt: Retained<NSMutableDictionary<NSString, AnyObject>> = NSMutableDictionary::new();
    let no_ui = NSString::from_str("NoUI");
    open.insert(&*NSString::from_str("Guest"), &*yes);
    open.insert(&*NSString::from_str("UIOption"), &*no_ui);
    mnt.insert(&*NSString::from_str("SoftMount"), &*yes);
    let mut points: *const c_void = std::ptr::null();
    let r = unsafe {
        NetFSMountURLSync(
            Retained::as_ptr(&url).cast(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            Retained::as_ptr(&open).cast(),
            Retained::as_ptr(&mnt).cast(),
            &mut points,
        )
    };
    if r != 0 {
        return Err(format!("mounting {share}: error {r}"));
    }
    if points.is_null() {
        return Ok(String::new());
    }
    // The array returned is owned by the caller.
    let points = unsafe { Retained::from_raw(points as *mut NSArray<NSString>) }.ok_or("no mount point")?;
    Ok(points.firstObject().map(|p| p.to_string()).unwrap_or_default())
}

/// The iMac's shares mounted now, by anyone: (share, mount point).
pub fn mounted(ip: Ipv4Addr) -> Vec<(String, String)> {
    let mut v = Vec::new();
    let mut buf: *mut libc::statfs = std::ptr::null_mut();
    let n = unsafe { libc::getmntinfo(&mut buf, libc::MNT_NOWAIT) };
    if n <= 0 || buf.is_null() {
        return v;
    }
    let host = ip.to_string();
    for fs in unsafe { std::slice::from_raw_parts(buf, n as usize) } {
        let kind = unsafe { CStr::from_ptr(fs.f_fstypename.as_ptr()) };
        if kind.to_bytes() != b"smbfs" {
            continue;
        }
        let from = unsafe { CStr::from_ptr(fs.f_mntfromname.as_ptr()) }.to_string_lossy();
        let on = unsafe { CStr::from_ptr(fs.f_mntonname.as_ptr()) }.to_string_lossy();
        // //[user[:password]@]host/share
        let rest = from.trim_start_matches('/');
        let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
        if let Some((h, share)) = rest.split_once('/') {
            if h.split(':').next() == Some(host.as_str()) {
                v.push((decode(share), on.into_owned()));
            }
        }
    }
    v
}

/// Unmounts a share. `force` when the iMac is gone, so a file left open
/// does not keep a dead volume around.
pub fn unmount(path: &str, force: bool) -> Result<(), String> {
    let c = std::ffi::CString::new(path).map_err(|e| e.to_string())?;
    if unsafe { libc::unmount(c.as_ptr(), if force { libc::MNT_FORCE } else { 0 }) } == 0 {
        return Ok(());
    }
    let mut cmd = Command::new("/usr/sbin/diskutil");
    cmd.arg("unmount");
    if force {
        cmd.arg("force");
    }
    match cmd.arg(path).output() {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view() {
        let text = "Share                                           Type    Comments\n\
-------------------------------\n\
Retinet                                         Disk    \n\
Macintosh HD                                    Disk    \n\
A share with a name longer than its column, yes Disk\n\
IPC$                                            Pipe    IPC Service\n\
\n\
4 shares listed\n";
        assert_eq!(
            parse_view(text),
            ["Retinet", "Macintosh HD", "A share with a name longer than its column, yes"]
        );
    }

    #[test]
    fn coding() {
        assert_eq!(encode("Macintosh HD"), "Macintosh%20HD");
        assert_eq!(decode("Macintosh%20HD"), "Macintosh HD");
        assert_eq!(decode("100%"), "100%");
    }
}
