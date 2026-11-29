//! NBD client: an export of the iMac as /dev/nbdN, through the kernel's nbd
//! driver (no nbd-client needed).
//!
//! The fixed-newstyle handshake (NBD_OPT_LIST, NBD_OPT_GO, or EXPORT_NAME on
//! servers without GO) is done here; the connected socket is then handed to
//! the kernel with the nbd ioctls. NBD_DO_IT blocks for the life of the
//! connection, so it runs on a thread per device.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::thread::JoinHandle;
use std::time::Duration;

const NBD_PORT: u16 = 10809;
const NBDMAGIC: &[u8; 8] = b"NBDMAGIC";
const IHAVEOPT: u64 = 0x49484156454F5054;
const REPLY_MAGIC: u64 = 0x3E889045565A9;
const FLAG_FIXED_NEWSTYLE: u16 = 1;
const FLAG_NO_ZEROES: u16 = 2;
const OPT_EXPORT_NAME: u32 = 1;
const OPT_ABORT: u32 = 2;
const OPT_LIST: u32 = 3;
const OPT_GO: u32 = 7;
const REP_ACK: u32 = 1;
const REP_SERVER: u32 = 2;
const REP_INFO: u32 = 3;
const REP_ERR_UNSUP: u32 = (1 << 31) + 1;
const INFO_EXPORT: u16 = 0;

// linux/nbd.h: _IO(0xab, n); linux/fs.h: BLKRRPART = _IO(0x12, 95)
const NBD_SET_SOCK: u64 = 0xAB00;
const NBD_SET_BLKSIZE: u64 = 0xAB01;
const NBD_DO_IT: u64 = 0xAB03;
const NBD_CLEAR_SOCK: u64 = 0xAB04;
const NBD_CLEAR_QUE: u64 = 0xAB05;
const NBD_SET_SIZE_BLOCKS: u64 = 0xAB07;
const NBD_DISCONNECT: u64 = 0xAB08;
const NBD_SET_TIMEOUT: u64 = 0xAB09;
const NBD_SET_FLAGS: u64 = 0xAB0A;
const BLKRRPART: u64 = 0x125F;

fn err(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::other(msg.into())
}

fn handshake(host: IpAddr) -> std::io::Result<(TcpStream, bool)> {
    let mut s = TcpStream::connect_timeout(&SocketAddr::new(host, NBD_PORT), Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut hello = [0u8; 18];
    s.read_exact(&mut hello)?;
    if &hello[..8] != NBDMAGIC || u64::from_be_bytes(hello[8..16].try_into().unwrap()) != IHAVEOPT {
        return Err(err("not a newstyle NBD server"));
    }
    let flags = u16::from_be_bytes([hello[16], hello[17]]);
    if flags & FLAG_FIXED_NEWSTYLE == 0 {
        return Err(err("server does not speak fixed newstyle"));
    }
    let client = (FLAG_FIXED_NEWSTYLE | (flags & FLAG_NO_ZEROES)) as u32;
    s.write_all(&client.to_be_bytes())?;
    Ok((s, client & FLAG_NO_ZEROES as u32 != 0))
}

fn option(s: &mut TcpStream, opt: u32, data: &[u8]) -> std::io::Result<()> {
    let mut m = Vec::with_capacity(16 + data.len());
    m.extend_from_slice(&IHAVEOPT.to_be_bytes());
    m.extend_from_slice(&opt.to_be_bytes());
    m.extend_from_slice(&(data.len() as u32).to_be_bytes());
    m.extend_from_slice(data);
    s.write_all(&m)
}

fn reply(s: &mut TcpStream) -> std::io::Result<(u32, Vec<u8>)> {
    let mut h = [0u8; 20];
    s.read_exact(&mut h)?;
    if u64::from_be_bytes(h[..8].try_into().unwrap()) != REPLY_MAGIC {
        return Err(err("bad option reply"));
    }
    let rtype = u32::from_be_bytes(h[12..16].try_into().unwrap());
    let len = u32::from_be_bytes(h[16..20].try_into().unwrap()) as usize;
    let mut data = vec![0u8; len];
    s.read_exact(&mut data)?;
    Ok((rtype, data))
}

/// Export names the server offers to this machine.
pub fn list(host: IpAddr) -> std::io::Result<Vec<String>> {
    let (mut s, _) = handshake(host)?;
    option(&mut s, OPT_LIST, &[])?;
    let mut names = Vec::new();
    loop {
        let (rtype, data) = reply(&mut s)?;
        match rtype {
            REP_SERVER if data.len() >= 4 => {
                let n = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
                names.push(String::from_utf8_lossy(&data[4..(4 + n).min(data.len())]).into_owned());
            }
            REP_ACK => break,
            _ => return Err(err(format!("export list refused (reply {rtype:#x})"))),
        }
    }
    let _ = option(&mut s, OPT_ABORT, &[]);
    Ok(names)
}

/// Opens `name`: (socket in transmission phase, size, transmission flags).
fn open(host: IpAddr, name: &str) -> std::io::Result<(TcpStream, u64, u16)> {
    let (mut s, no_zeroes) = handshake(host)?;
    let mut go = (name.len() as u32).to_be_bytes().to_vec();
    go.extend_from_slice(name.as_bytes());
    go.extend_from_slice(&0u16.to_be_bytes());
    option(&mut s, OPT_GO, &go)?;
    let mut export = None;
    loop {
        let (rtype, data) = reply(&mut s)?;
        if rtype == REP_INFO && data.len() >= 12 && u16::from_be_bytes([data[0], data[1]]) == INFO_EXPORT {
            export = Some((
                u64::from_be_bytes(data[2..10].try_into().unwrap()),
                u16::from_be_bytes([data[10], data[11]]),
            ));
        } else if rtype == REP_ACK {
            break;
        } else if rtype == REP_ERR_UNSUP {
            // Old server: NBD_OPT_EXPORT_NAME ends the handshake directly.
            option(&mut s, OPT_EXPORT_NAME, name.as_bytes())?;
            let mut r = [0u8; 10];
            s.read_exact(&mut r)?;
            if !no_zeroes {
                let mut z = [0u8; 124];
                s.read_exact(&mut z)?;
            }
            export = Some((u64::from_be_bytes(r[..8].try_into().unwrap()), u16::from_be_bytes([r[8], r[9]])));
            break;
        } else if rtype & (1 << 31) != 0 {
            return Err(err(format!("export {name:?} refused (reply {rtype:#x})")));
        }
    }
    let (size, flags) = export.ok_or_else(|| err(format!("no size for export {name:?}")))?;
    s.set_read_timeout(None)?;
    Ok((s, size, flags))
}

fn ioctl(fd: i32, req: u64, arg: libc::c_ulong) -> std::io::Result<()> {
    if unsafe { libc::ioctl(fd, req as _, arg) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub struct Attached {
    pub dev: String,
    thread: Option<JoinHandle<()>>,
}

/// Connects export `name` to `dev` (/dev/nbdN); returns once the device is
/// usable and its partitions are scanned.
pub fn attach(host: IpAddr, name: &str, dev: &str) -> std::io::Result<Attached> {
    let (sock, size, flags) = open(host, name)?;
    let file = std::fs::OpenOptions::new().read(true).write(true).open(dev)?;
    let fd = file.as_raw_fd();
    // 512-byte blocks: the block size is also the logical sector size the
    // kernel reads partition tables with, and disks partitioned with 512-byte
    // sectors (Macs among them) put the GPT header at byte 512. With 4 KiB
    // blocks it would be looked for at byte 4096, and no partitions appear.
    ioctl(fd, NBD_SET_BLKSIZE, 512)?;
    ioctl(fd, NBD_SET_SIZE_BLOCKS, (size / 512) as _)?;
    ioctl(fd, NBD_SET_FLAGS, flags as _)?;
    ioctl(fd, NBD_SET_TIMEOUT, 30)?;
    let sfd = sock.into_raw_fd();
    if let Err(e) = ioctl(fd, NBD_SET_SOCK, sfd as _) {
        unsafe { libc::close(sfd) };
        return Err(e);
    }
    let thread = std::thread::spawn(move || {
        // Blocks until NBD_DISCONNECT or the connection drops.
        let _ = ioctl(file.as_raw_fd(), NBD_DO_IT, 0);
        let _ = ioctl(file.as_raw_fd(), NBD_CLEAR_QUE, 0);
        let _ = ioctl(file.as_raw_fd(), NBD_CLEAR_SOCK, 0);
        // The kernel held its own reference to the socket; ours goes now.
        unsafe { libc::close(sfd) };
    });
    // The kernel publishes the serving pid once NBD_DO_IT runs.
    let pidfile = format!("/sys/block/{}/pid", dev.trim_start_matches("/dev/"));
    for _ in 0..100 {
        if std::path::Path::new(&pidfile).exists() {
            // The partition table is scanned only on request (or next open).
            if let Ok(f) = std::fs::File::open(dev) {
                let _ = ioctl(f.as_raw_fd(), BLKRRPART, 0);
            }
            return Ok(Attached { dev: dev.to_string(), thread: Some(thread) });
        }
        if thread.is_finished() {
            return Err(err(format!("kernel refused {dev} for {name:?}")));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(err(format!("{dev} did not come up for {name:?}")))
}

impl Attached {
    pub fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    pub fn detach(mut self) {
        if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&self.dev) {
            let _ = ioctl(f.as_raw_fd(), NBD_DISCONNECT, 0);
            let _ = ioctl(f.as_raw_fd(), NBD_CLEAR_SOCK, 0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A /dev/nbdN not connected to anything.
pub fn free_device() -> Option<String> {
    let max: u32 = std::fs::read_to_string("/sys/module/nbd/parameters/nbds_max").ok()?.trim().parse().ok()?;
    (0..max).map(|i| format!("nbd{i}")).find(|n| !std::path::Path::new(&format!("/sys/block/{n}/pid")).exists()).map(|n| format!("/dev/{n}"))
}

pub fn readonly(dev: &str) -> bool {
    std::fs::read_to_string(format!("/sys/block/{}/ro", dev.trim_start_matches("/dev/"))).is_ok_and(|s| s.trim() == "1")
}
