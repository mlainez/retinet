// SPDX-License-Identifier: MIT
//! USB/IP client: the iMac's USB devices on this machine's virtual host
//! controller (vhci_hcd), without the usbip tool.
//!
//! Protocol (Documentation/usb/usbip_protocol.rst): OP_REQ_DEVLIST lists the
//! devices nobody has imported yet; OP_REQ_IMPORT claims one on a TCP
//! connection, which is then handed to the kernel by writing
//! "<port> <sockfd> <devid> <speed>" to vhci_hcd's attach file. The port is
//! recorded in /var/run/vhci_hcd/port<N> as "<host> <tcp port> <busid>", as
//! the usbip tool does, so `usbip port` shows it too.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::time::Duration;

const USBIP_PORT: u16 = 3240;
const VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const DEVICE_SIZE: usize = 312; // usbip_usb_device
const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";
const STATE_DIR: &str = "/var/run/vhci_hcd";
const VDEV_ST_NULL: u32 = 4;
const USB_SPEED_SUPER: u32 = 5;

#[derive(Clone, Debug)]
pub struct Device {
    pub busid: String,
    pub busnum: u32,
    pub devnum: u32,
    pub speed: u32,
    pub vendor: u16,
    pub product: u16,
}

impl Device {
    fn parse(b: &[u8]) -> Device {
        let u32_at = |o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap());
        let u16_at = |o: usize| u16::from_be_bytes(b[o..o + 2].try_into().unwrap());
        let busid = &b[256..288];
        let end = busid.iter().position(|&c| c == 0).unwrap_or(32);
        Device {
            busid: String::from_utf8_lossy(&busid[..end]).into_owned(),
            busnum: u32_at(288),
            devnum: u32_at(292),
            speed: u32_at(296),
            vendor: u16_at(300),
            product: u16_at(302),
        }
    }
}

fn connect(host: IpAddr) -> std::io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&SocketAddr::new(host, USBIP_PORT), Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_nodelay(true)?;
    Ok(s)
}

fn header(code: u16) -> [u8; 8] {
    let mut h = [0u8; 8];
    h[..2].copy_from_slice(&VERSION.to_be_bytes());
    h[2..4].copy_from_slice(&code.to_be_bytes());
    h
}

/// Reads a reply header; Err unless it is `code` with status 0.
fn reply(s: &mut TcpStream, code: u16) -> std::io::Result<()> {
    let mut h = [0u8; 8];
    s.read_exact(&mut h)?;
    let got = u16::from_be_bytes([h[2], h[3]]);
    let status = u32::from_be_bytes(h[4..8].try_into().unwrap());
    if got != code || status != 0 {
        return Err(std::io::Error::other(format!("reply {got:#06x} status {status}")));
    }
    Ok(())
}

/// Devices the iMac exports that nobody has imported yet.
pub fn list(host: IpAddr) -> std::io::Result<Vec<Device>> {
    let mut s = connect(host)?;
    s.write_all(&header(OP_REQ_DEVLIST))?;
    reply(&mut s, OP_REP_DEVLIST)?;
    let mut n = [0u8; 4];
    s.read_exact(&mut n)?;
    let mut out = Vec::new();
    for _ in 0..u32::from_be_bytes(n) {
        let mut d = [0u8; DEVICE_SIZE];
        s.read_exact(&mut d)?;
        let dev = Device::parse(&d);
        // Interface descriptors: 4 bytes each.
        let mut ifs = vec![0u8; 4 * d[DEVICE_SIZE - 1] as usize];
        s.read_exact(&mut ifs)?;
        out.push(dev);
    }
    Ok(out)
}

/// Claims `busid` on the iMac; the connection then carries its traffic.
pub fn import(host: IpAddr, busid: &str) -> std::io::Result<(TcpStream, Device)> {
    let mut s = connect(host)?;
    let mut req = header(OP_REQ_IMPORT).to_vec();
    let mut id = [0u8; 32];
    id[..busid.len().min(31)].copy_from_slice(&busid.as_bytes()[..busid.len().min(31)]);
    req.extend_from_slice(&id);
    s.write_all(&req)?;
    reply(&mut s, OP_REP_IMPORT)?;
    let mut d = [0u8; DEVICE_SIZE];
    s.read_exact(&mut d)?;
    let dev = Device::parse(&d);
    if dev.busid != busid {
        return Err(std::io::Error::other(format!("imported {} instead of {busid}", dev.busid)));
    }
    s.set_read_timeout(None)?;
    Ok((s, dev))
}

/// One vhci port: (port, status, local bus id of the device on it).
#[derive(Debug)]
pub struct Port {
    pub hub: String,
    pub port: u32,
    pub status: u32,
    pub local_busid: String,
}

/// vhci's status files: "hub port sta spd dev sockfd local_busid".
pub fn ports() -> Vec<Port> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir(VHCI) else { return out };
    for e in dir.flatten() {
        if !e.file_name().to_string_lossy().starts_with("status") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() == 7 {
                out.push(Port {
                    hub: f[0].to_string(),
                    port: f[1].parse().unwrap_or(u32::MAX),
                    status: f[2].parse().unwrap_or(0),
                    local_busid: f[6].to_string(),
                });
            }
        }
    }
    out
}

/// Attaches an imported device to a free port of the right speed.
pub fn attach(host: IpAddr, sock: TcpStream, dev: &Device) -> std::io::Result<u32> {
    let hub = if dev.speed >= USB_SPEED_SUPER { "ss" } else { "hs" };
    let port = ports()
        .into_iter()
        .find(|p| p.hub == hub && p.status == VDEV_ST_NULL)
        .ok_or_else(|| std::io::Error::other("no free vhci port"))?
        .port;
    let devid = (dev.busnum << 16) | dev.devnum;
    let cmd = format!("{port} {} {devid} {}", sock.as_raw_fd(), dev.speed);
    std::fs::write(format!("{VHCI}/attach"), cmd)?;
    // The kernel holds its own reference to the socket now.
    drop(sock);
    let _ = std::fs::create_dir_all(STATE_DIR);
    let _ = std::fs::write(format!("{STATE_DIR}/port{port}"), format!("{host} {USBIP_PORT} {}\n", dev.busid));
    Ok(port)
}

/// Remote bus ids of the ports attached from `host` (from the state files).
pub fn attached(host: IpAddr) -> Vec<(u32, String)> {
    let used: Vec<u32> = ports().into_iter().filter(|p| p.status != VDEV_ST_NULL).map(|p| p.port).collect();
    let mut out = Vec::new();
    for port in used {
        let Ok(s) = std::fs::read_to_string(format!("{STATE_DIR}/port{port}")) else { continue };
        let f: Vec<&str> = s.split_whitespace().collect();
        if f.len() == 3 && f[0] == host.to_string() {
            out.push((port, f[2].to_string()));
        }
    }
    out
}

/// Detaches a port. Its device's drivers are disconnected first (authorized
/// = 0) while the connection is still up, so transfers in flight are
/// cancelled through it; detaching under a busy driver can leave transfers
/// that never complete.
pub fn detach(port: u32) {
    if let Some(p) = ports().into_iter().find(|p| p.port == port) {
        if p.local_busid != "0-0" {
            let _ = std::fs::write(format!("/sys/bus/usb/devices/{}/authorized", p.local_busid), "0");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let _ = std::fs::write(format!("{VHCI}/detach"), port.to_string());
    let _ = std::fs::remove_file(format!("{STATE_DIR}/port{port}"));
}
