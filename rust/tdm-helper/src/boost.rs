// SPDX-License-Identifier: MIT
//! Keeps the GPU that encodes the stream at full clock while streaming, and
//! restores it.
//!
//! Left to power management, the video encoder sleeps between frames and
//! wakes too slowly: on a Radeon RX 7800 XT a 4K frame then takes 16-28 ms
//! instead of about 7 ms.
//!
//!   amdgpu   video engine clocks (pp_dpm_vclk/dclk) pinned to the top level
//!   i915     minimum GT frequency raised to RP0 (media follows the GT clock)
//!   xe       same, per GT
//!   others   nothing to do
//!
//! Every value changed is saved to /run/tdm-gpu-boost.<node> first and
//! written back by `off`, in reverse order.

use std::fs;
use std::path::Path;

fn saved_path(node: &str) -> String {
    format!("/run/tdm-gpu-boost.{node}")
}

/// Indices of a DPM clock's levels ("0: 513Mhz", ...), without the sleep
/// state "S:".
fn levels(file: &Path) -> Vec<String> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split(':').next())
        .filter(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_digit()))
        .map(String::from)
        .collect()
}

fn set_saving(saved: &mut String, file: &Path, value: &str) {
    let Ok(old) = fs::read_to_string(file) else { return };
    saved.push_str(&format!("{}={}\n", file.display(), old.trim()));
    let _ = fs::write(file, value);
}

fn intel_pairs(dev: &Path) -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    for card in fs::read_dir(dev.join("drm")).into_iter().flatten().flatten() {
        let rp0 = card.path().join("gt_RP0_freq_mhz");
        if let Ok(v) = fs::read_to_string(&rp0) {
            out.push((card.path().join("gt_min_freq_mhz"), v.trim().to_string()));
        }
    }
    for tile in fs::read_dir(dev).into_iter().flatten().flatten() {
        if !tile.file_name().to_string_lossy().starts_with("tile") {
            continue;
        }
        for gt in fs::read_dir(tile.path()).into_iter().flatten().flatten() {
            let freq = gt.path().join("freq0");
            if let Ok(v) = fs::read_to_string(freq.join("rp0_freq")) {
                out.push((freq.join("min_freq"), v.trim().to_string()));
            }
        }
    }
    out
}

pub fn on(node: &str) -> Result<(), String> {
    let dev = Path::new("/sys/class/drm").join(node).join("device");
    let saved_file = saved_path(node);
    if Path::new(&saved_file).exists() {
        return Ok(()); // already on
    }
    let driver = fs::canonicalize(dev.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let mut saved = String::new();
    match driver.as_str() {
        "amdgpu" => {
            set_saving(&mut saved, &dev.join("power_dpm_force_performance_level"), "manual");
            for clk in ["pp_dpm_vclk", "pp_dpm_dclk"] {
                let f = dev.join(clk);
                if let Some(top) = levels(&f).last() {
                    let _ = fs::write(&f, top);
                }
            }
        }
        "i915" | "xe" => {
            for (file, value) in intel_pairs(&dev) {
                set_saving(&mut saved, &file, &value);
            }
        }
        _ => {}
    }
    fs::write(&saved_file, saved).map_err(|e| format!("{saved_file}: {e}"))
}

pub fn off(node: &str) -> Result<(), String> {
    let dev = Path::new("/sys/class/drm").join(node).join("device");
    let saved_file = saved_path(node);
    let Ok(saved) = fs::read_to_string(&saved_file) else { return Ok(()) };
    // amdgpu: allow every level again before leaving manual mode.
    for clk in ["pp_dpm_vclk", "pp_dpm_dclk"] {
        let f = dev.join(clk);
        let all = levels(&f);
        if !all.is_empty() {
            let _ = fs::write(&f, all.join(" "));
        }
    }
    // Reverse order, e.g. an Intel minimum restored below a lowered maximum.
    for line in saved.lines().rev() {
        if let Some((file, value)) = line.split_once('=') {
            let _ = fs::write(file, value);
        }
    }
    fs::remove_file(&saved_file).map_err(|e| e.to_string())
}
