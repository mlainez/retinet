// SPDX-License-Identifier: MIT
//! tdm-helper: the root side of the iMac target display.
//!
//!   tdm-helper devices --to IP
//!       Attaches the iMac's USB devices through USB/IP (camera, microphone,
//!       Bluetooth, keyboard, anything plugged in) until SIGINT or SIGTERM,
//!       then detaches them. The iMac's disks are SMB shares, which the
//!       desktop mounts as the user: they need no root.
//!   tdm-helper boost on|off renderDN
//!       Keeps that GPU at full clock while it encodes the stream.
//!   tdm-helper list IP
//!       Prints the USB devices the iMac offers (no root needed).

mod boost;
mod usbip;

use std::collections::HashMap;
use std::net::IpAddr;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    QUIT.store(true, Ordering::Relaxed);
}

const USAGE: &str = "usage: tdm-helper devices --to IP
       tdm-helper boost on|off renderDN
       tdm-helper list IP";

fn describe(d: &usbip::Device) -> String {
    format!("{:04x}:{:04x}", d.vendor, d.product)
}

/// Attaches exported devices that are not attached yet.
///
/// The iMac lists only devices nobody has attached, so a device attached
/// here is absent from its list: absence never means "gone". A device
/// unplugged from the iMac closes its connection and the kernel frees its
/// port by itself.
fn usb_sync(host: IpAddr, known: &mut HashMap<String, String>) {
    let Ok(remote) = usbip::list(host) else { return };
    let attached = usbip::attached(host);
    known.retain(|busid, desc| {
        let here = attached.iter().any(|(_, b)| b == busid) || remote.iter().any(|d| &d.busid == busid);
        if !here {
            println!("usb  - {busid:8} {desc}");
        }
        here
    });
    for dev in remote {
        if attached.iter().any(|(_, b)| *b == dev.busid) {
            continue;
        }
        let first = !known.contains_key(&dev.busid);
        match usbip::import(host, &dev.busid).and_then(|(sock, d)| usbip::attach(host, sock, &d).map(|p| (p, d))) {
            Ok((port, d)) => {
                if first {
                    println!("usb  + {:8} {} (port {port})", d.busid, describe(&d));
                }
                known.insert(d.busid.clone(), describe(&d));
            }
            Err(e) => {
                if first {
                    println!("usb  ! {:8} {}: {e}", dev.busid, describe(&dev));
                }
                known.insert(dev.busid.clone(), describe(&dev));
            }
        }
    }
}

fn devices(args: &[String]) -> Result<(), String> {
    let host: IpAddr = match args {
        [flag, ip] if flag == "--to" => ip.parse().map_err(|_| USAGE.to_string())?,
        _ => return Err(USAGE.into()),
    };
    if unsafe { libc::geteuid() } != 0 {
        return Err("needs root (USB/IP attach)".into());
    }
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    let _ = Command::new("modprobe").arg("vhci-hcd").status();
    let mut known = HashMap::new();
    println!("attaching the USB devices {host} shares (SIGINT releases them)");
    while !QUIT.load(Ordering::Relaxed) {
        usb_sync(host, &mut known);
        for _ in 0..20 {
            if QUIT.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    for (port, busid) in usbip::attached(host) {
        usbip::detach(port);
        println!("usb  - {busid}");
    }
    Ok(())
}

fn list(args: &[String]) -> Result<(), String> {
    let host: IpAddr = args.first().and_then(|v| v.parse().ok()).ok_or(USAGE)?;
    match usbip::list(host) {
        Ok(devs) => {
            for d in devs {
                println!("usb  {:8} {} speed {}", d.busid, describe(&d), d.speed);
            }
        }
        Err(e) => println!("usb  ! {e}"),
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("devices") => devices(&args[1..]),
        Some("boost") => match (args.get(1).map(String::as_str), args.get(2)) {
            (Some(op), Some(node)) if node.starts_with("renderD") && node[7..].chars().all(|c| c.is_ascii_digit()) => {
                if op == "on" {
                    boost::on(node)
                } else if op == "off" {
                    boost::off(node)
                } else {
                    Err(USAGE.into())
                }
            }
            _ => Err(USAGE.into()),
        },
        Some("list") => list(&args[1..]),
        _ => Err(USAGE.into()),
    };
    if let Err(e) = r {
        eprintln!("tdm-helper: {e}");
        std::process::exit(1);
    }
}
