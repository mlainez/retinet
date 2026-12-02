// SPDX-License-Identifier: MIT
//! The panel's backlight, set from the heartbeat's " b=<percent>".

use std::path::PathBuf;

pub struct Backlight {
    dir: PathBuf,
    max: i32,
    boot: i32,
    /// What tdm last wrote, None while the level from boot applies.
    now: Option<i32>,
}

fn read_int(path: PathBuf) -> Option<i32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl Backlight {
    /// Of /sys/class/backlight, a "raw" (GPU) device first, then "platform",
    /// then "firmware" (ACPI; the only one on the iMac15,1).
    pub fn find() -> Option<Backlight> {
        let rank = |t: &str| ["raw", "platform", "firmware"].iter().position(|&x| x == t);
        let dir = std::fs::read_dir("/sys/class/backlight")
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter_map(|d| {
                let t = std::fs::read_to_string(d.join("type")).ok()?;
                Some((rank(t.trim())?, d))
            })
            .min_by_key(|(r, _)| *r)?
            .1;
        let max = read_int(dir.join("max_brightness")).filter(|&m| m > 0)?;
        let boot = read_int(dir.join("brightness"))?;
        eprintln!("tdm: backlight {}, {boot} of {max}", dir.display());
        Some(Backlight { dir, max, boot, now: None })
    }

    fn write(&mut self, v: i32) {
        if self.now == Some(v) {
            return;
        }
        if std::fs::write(self.dir.join("brightness"), format!("{v}\n")).is_ok() {
            self.now = Some(v);
        }
    }

    /// The lowest level, while the panel sleeps; set() restores one.
    pub fn off(&mut self) {
        self.write(0);
    }

    /// A percentage, or None for the level from boot. Never 0: the panel
    /// would go dark.
    pub fn set(&mut self, percent: Option<i32>) {
        match percent.filter(|&p| p >= 0) {
            Some(p) => {
                let v = (p.min(100) * self.max + 50) / 100;
                self.write(v.max(1));
            }
            None => {
                if self.now.is_some() {
                    let boot = self.boot;
                    self.write(boot);
                }
                self.now = None;
            }
        }
    }
}
