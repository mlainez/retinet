//! Mounts the filesystems of attached NBD disks for the desktop user under
//! /run/media/<user>/, where file managers list them.
//!
//! Read-only exports (the iMac's internal disks) are mounted read-only
//! without journal replay. APFS goes through apfs-fuse (read-only); a Fusion
//! Drive is one APFS container over two disks (same container UUID), mounted
//! once with both (`apfs-fuse -f <second> <main>`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Mounter {
    uid: u32,
    gid: u32,
    base: PathBuf,
    /// export name -> mount points (with whether they are FUSE mounts)
    mounts: HashMap<String, Vec<(PathBuf, bool)>>,
    /// APFS partitions waiting for their Fusion partner: uuid -> (export, path)
    apfs: HashMap<String, Vec<(String, String)>>,
}

fn run(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// `lsblk -P` lines: KEY="value" pairs.
fn lsblk(dev: &str) -> Vec<HashMap<String, String>> {
    let Ok(out) = run(Command::new("lsblk").args(["-P", "-o", "PATH,FSTYPE,LABEL,UUID", dev])) else {
        return vec![];
    };
    out.lines()
        .map(|line| {
            let mut m = HashMap::new();
            let mut rest = line;
            while let Some(eq) = rest.find("=\"") {
                let key = rest[..eq].trim().to_string();
                let after = &rest[eq + 2..];
                let end = after.find('"').unwrap_or(after.len());
                m.insert(key, after[..end].to_string());
                rest = &after[(end + 1).min(after.len())..];
            }
            m
        })
        .collect()
}

/// APFS container superblock: is the Fusion flag (NX_INCOMPAT_FUSION) set?
fn apfs_is_fusion(path: &str) -> bool {
    let mut sb = [0u8; 72];
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    if std::io::Read::read_exact(&mut f, &mut sb).is_err() || &sb[32..36] != b"NXSB" {
        return false;
    }
    u64::from_le_bytes(sb[64..72].try_into().unwrap()) & 0x100 != 0
}

fn apfs_fuse() -> String {
    let bundled = "/usr/local/libexec/tdm/apfs-fuse";
    if Path::new(bundled).exists() {
        bundled.into()
    } else {
        "apfs-fuse".into()
    }
}

impl Mounter {
    pub fn new(user: &str) -> Result<Mounter, String> {
        let pw = unsafe { libc::getpwnam(std::ffi::CString::new(user).unwrap().as_ptr()) };
        if pw.is_null() {
            return Err(format!("no user {user}"));
        }
        let (uid, gid) = unsafe { ((*pw).pw_uid, (*pw).pw_gid) };
        Ok(Mounter { uid, gid, base: PathBuf::from(format!("/run/media/{user}")), mounts: HashMap::new(), apfs: HashMap::new() })
    }

    fn target(&self, label: &str) -> PathBuf {
        let clean: String =
            format!("iMac {label}").chars().map(|c| if c.is_alphanumeric() || " .-_".contains(c) { c } else { '_' }).collect();
        let mut p = self.base.join(clean.trim());
        let mut n = 2;
        while p.exists() {
            p = self.base.join(format!("{} {n}", clean.trim()));
            n += 1;
        }
        p
    }

    pub fn mount_all(&mut self, export: &str, dev: &str, readonly: bool) {
        let _ = Command::new("udevadm").args(["settle", "-t", "5"]).status();
        for part in lsblk(dev) {
            let (Some(path), Some(fstype)) = (part.get("PATH"), part.get("FSTYPE")) else { continue };
            if fstype.is_empty() {
                continue;
            }
            let label = part.get("LABEL").filter(|l| !l.is_empty()).cloned().unwrap_or_else(|| {
                Path::new(path).file_name().unwrap().to_string_lossy().into_owned()
            });
            if fstype == "apfs" {
                self.apfs_partition(export, path, part.get("UUID").cloned().unwrap_or_default(), &label);
            } else {
                self.mount(export, path, fstype, &label, readonly);
            }
        }
    }

    /// A Fusion container is mounted once both halves are here; any other
    /// APFS container at once.
    fn apfs_partition(&mut self, export: &str, path: &str, uuid: String, label: &str) {
        if !apfs_is_fusion(path) {
            self.mount_apfs(&[export], path, None, label);
            return;
        }
        let parts = self.apfs.entry(uuid.clone()).or_default();
        parts.push((export.to_string(), path.to_string()));
        if parts.len() < 2 {
            println!("disk   {path}: half of a Fusion Drive, waiting for the other half");
            return;
        }
        let parts = self.apfs.remove(&uuid).unwrap();
        let (a, b) = (&parts[0], &parts[1]);
        // Which half holds the main superblock: try one order, then the other.
        if !self.mount_apfs(&[&a.0, &b.0], &a.1, Some(&b.1), label) {
            self.mount_apfs(&[&a.0, &b.0], &b.1, Some(&a.1), label);
        }
    }

    fn mount_apfs(&mut self, exports: &[&str], main: &str, tier2: Option<&str>, label: &str) -> bool {
        let mp = self.target(label);
        let _ = std::fs::create_dir_all(&mp);
        let mut cmd = Command::new(apfs_fuse());
        cmd.args(["-o", &format!("allow_other,uid={},gid={}", self.uid, self.gid)]);
        if let Some(t) = tier2 {
            cmd.args(["-f", t]);
        }
        cmd.arg(main).arg(&mp);
        match run(&mut cmd) {
            Ok(_) => {
                let what = tier2.map(|t| format!("Fusion {main} + {t}")).unwrap_or_else(|| main.to_string());
                println!("disk   {what} (apfs, read-only) -> {}", mp.display());
                for e in exports {
                    self.mounts.entry(e.to_string()).or_default().push((mp.clone(), true));
                }
                true
            }
            Err(e) => {
                println!("disk ! {main} (apfs): {e}");
                let _ = std::fs::remove_dir(&mp);
                false
            }
        }
    }

    fn mount(&mut self, export: &str, path: &str, fstype: &str, label: &str, readonly: bool) {
        let mp = self.target(label);
        let _ = std::fs::create_dir_all(&mp);
        let mut opts: Vec<String> = Vec::new();
        if readonly {
            opts.push("ro".into());
        }
        let mut fs = fstype.to_string();
        match fstype {
            "vfat" | "exfat" | "ntfs" | "ntfs3" => {
                opts.push(format!("uid={},gid={},umask=022", self.uid, self.gid));
                if fstype == "ntfs" {
                    fs = "ntfs3".into();
                }
            }
            "ext3" | "ext4" if readonly => opts.push("noload".into()),
            "xfs" if readonly => opts.push("norecovery".into()),
            "btrfs" if readonly => opts.push("rescue=nologreplay".into()),
            _ => {}
        }
        let mut cmd = Command::new("mount");
        cmd.args(["-t", &fs]);
        if !opts.is_empty() {
            cmd.args(["-o", &opts.join(",")]);
        }
        cmd.arg(path).arg(&mp);
        match run(&mut cmd) {
            Ok(_) => {
                println!("disk   {path} ({fstype}{}) -> {}", if readonly { ", read-only" } else { "" }, mp.display());
                self.mounts.entry(export.to_string()).or_default().push((mp, false));
            }
            Err(e) => {
                println!("disk ! {path} ({fstype}): {}", if e.is_empty() { "mount failed".into() } else { e });
                let _ = std::fs::remove_dir(&mp);
            }
        }
    }

    pub fn unmount(&mut self, export: &str) {
        self.apfs.retain(|_, parts| {
            parts.retain(|(e, _)| e != export);
            !parts.is_empty()
        });
        for (mp, fuse) in self.mounts.remove(export).unwrap_or_default().into_iter().rev() {
            let ok = if fuse {
                Command::new("fusermount3").arg("-u").arg(&mp).status().is_ok_and(|s| s.success())
                    || Command::new("fusermount").arg("-u").arg(&mp).status().is_ok_and(|s| s.success())
            } else {
                Command::new("umount").arg(&mp).status().is_ok_and(|s| s.success())
            };
            if !ok {
                let _ = Command::new("umount").arg("-l").arg(&mp).status();
            }
            let _ = std::fs::remove_dir(&mp);
        }
        // A Fusion mount is listed under both exports: drop it from the other.
        for list in self.mounts.values_mut() {
            list.retain(|(mp, _)| mp.exists());
        }
    }
}
