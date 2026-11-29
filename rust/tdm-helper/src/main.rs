//! tdm-helper: the root side of the iMac target display.
//!
//!   tdm-helper devices --to IP [--no-usb] [--no-disks] [--no-mount]
//!       Keeps this machine in sync with what the iMac shares, until SIGINT
//!       or SIGTERM: its USB devices through USB/IP (camera, microphone,
//!       Bluetooth, keyboard, anything plugged in), its disks through NBD
//!       (SD card and removable disks read-write, internal disks read-only),
//!       mounted for $TDM_USER under /run/media/<user>/. On exit everything
//!       is unmounted and detached.
//!   tdm-helper boost on|off renderDN
//!       Keeps that GPU at full clock while it encodes the stream.
//!   tdm-helper list IP
//!       Prints what the iMac offers (no root needed).

mod boost;
mod mounts;
mod nbd;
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

const USAGE: &str = "usage: tdm-helper devices --to IP [--no-usb] [--no-disks] [--no-mount]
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

fn disk_sync(host: IpAddr, connected: &mut HashMap<String, nbd::Attached>, mounter: &mut Option<mounts::Mounter>) {
    // A failed listing says nothing about the disks: keep them.
    let Ok(exports) = nbd::list(host) else { return };
    let exports: Vec<String> = exports
        .into_iter()
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)))
        .collect();
    let gone: Vec<String> =
        connected.iter().filter(|(n, a)| !exports.contains(n) || !a.alive()).map(|(n, _)| n.clone()).collect();
    for name in gone {
        if let Some(m) = mounter.as_mut() {
            m.unmount(&name);
        }
        let a = connected.remove(&name).unwrap();
        println!("disk - {name} ({})", a.dev);
        a.detach();
    }
    for name in exports {
        if connected.contains_key(&name) {
            continue;
        }
        let Some(dev) = nbd::free_device() else {
            println!("disk ! no free /dev/nbdN");
            return;
        };
        match nbd::attach(host, &name, &dev) {
            Ok(a) => {
                let ro = nbd::readonly(&dev);
                println!("disk + {name} -> {dev}{}", if ro { " (read-only)" } else { "" });
                if let Some(m) = mounter.as_mut() {
                    m.mount_all(&name, &dev, ro);
                }
                connected.insert(name, a);
            }
            Err(e) => println!("disk ! {name}: {e}"),
        }
    }
}

fn devices(args: &[String]) -> Result<(), String> {
    let mut host = None;
    let (mut usb, mut disks, mut mount) = (true, true, true);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--to" => host = it.next().and_then(|v| v.parse::<IpAddr>().ok()),
            "--no-usb" => usb = false,
            "--no-disks" => disks = false,
            "--no-mount" => mount = false,
            _ => return Err(USAGE.into()),
        }
    }
    let host = host.ok_or(USAGE)?;
    if unsafe { libc::geteuid() } != 0 {
        return Err("needs root (USB/IP and NBD attach)".into());
    }
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
    if usb {
        let _ = Command::new("modprobe").arg("vhci-hcd").status();
    }
    if disks {
        let _ = Command::new("modprobe").args(["nbd", "max_part=16"]).status();
        if std::fs::read_to_string("/sys/module/nbd/parameters/max_part").is_ok_and(|v| v.trim() == "0") {
            println!("disk ! nbd is loaded with max_part=0: partitions will not appear");
        }
    }
    let user = std::env::var("TDM_USER").or_else(|_| std::env::var("SUDO_USER")).unwrap_or_else(|_| "root".into());
    let mut mounter = if disks && mount { Some(mounts::Mounter::new(&user)?) } else { None };
    let mut known = HashMap::new();
    let mut connected: HashMap<String, nbd::Attached> = HashMap::new();
    println!("attaching what {host} shares (SIGINT releases it)");
    while !QUIT.load(Ordering::Relaxed) {
        if usb {
            usb_sync(host, &mut known);
        }
        if disks {
            disk_sync(host, &mut connected, &mut mounter);
        }
        for _ in 0..20 {
            if QUIT.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = Command::new("sync").status();
    for (name, a) in connected.drain() {
        if let Some(m) = mounter.as_mut() {
            m.unmount(&name);
        }
        println!("disk - {name} ({})", a.dev);
        a.detach();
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
    match nbd::list(host) {
        Ok(names) => names.iter().for_each(|n| println!("disk {n}")),
        Err(e) => println!("disk ! {e}"),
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
