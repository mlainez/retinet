// SPDX-License-Identifier: MIT
//! The machine's GPUs and whether they can encode the stream.
//!
//! A GPU qualifies when its VA-API driver has an H.264 encoder and a video
//! processor. The automatic choice prefers the GPU driving the screens
//! (GNOME composes the desktop there, so its buffers need not cross GPUs),
//! then the boot GPU. Paths are /dev/dri/by-path/pci-...-render when
//! available: render node numbers can change between boots.

use crate::net::json_escape;
use crate::vaenc::Display;
use std::fs;
use std::path::Path;

pub struct Gpu {
    pub path: String,
    pub node: String,
    pub name: String,
    pub driver: String,
    pub pci: String,
    pub screens: u32,
    pub boot: bool,
    pub can_encode: bool,
    pub reason: String,
}

fn sysfs(node: &str, file: &str) -> String {
    fs::read_to_string(format!("/sys/class/drm/{node}/device/{file}")).unwrap_or_default().trim().to_string()
}

fn base(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn connected_screens(node: &str) -> u32 {
    let mut n = 0;
    let Ok(cards) = fs::read_dir(format!("/sys/class/drm/{node}/device/drm")) else { return 0 };
    for card in cards.flatten() {
        let card_name = card.file_name().to_string_lossy().into_owned();
        if !card_name.starts_with("card") {
            continue;
        }
        let Ok(conns) = fs::read_dir(card.path()) else { continue };
        for c in conns.flatten() {
            let name = c.file_name().to_string_lossy().into_owned();
            if name.starts_with(&format!("{card_name}-"))
                && fs::read_to_string(c.path().join("status")).is_ok_and(|s| s.starts_with("connected"))
            {
                n += 1;
            }
        }
    }
    n
}

/// (vendor name, device name) from pci.ids.
fn pci_names(vendor: &str, device: &str) -> (Option<String>, Option<String>) {
    for path in ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids", "/usr/share/pci.ids"] {
        let Ok(text) = fs::read_to_string(path) else { continue };
        let mut vname = None;
        for line in text.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            if !line.starts_with('\t') {
                if vname.is_some() {
                    break;
                }
                if let Some(rest) = line.strip_prefix(&format!("{vendor}  ")) {
                    vname = Some(rest.trim().to_string());
                }
            } else if vname.is_some() {
                if let Some(rest) = line.strip_prefix(&format!("\t{device}  ")) {
                    return (vname, Some(rest.trim().to_string()));
                }
            }
        }
        if vname.is_some() {
            return (vname, None);
        }
    }
    (None, None)
}

fn name(node: &str, va_vendor: &str) -> String {
    let vid = sysfs(node, "vendor").trim_start_matches("0x").to_string();
    let did = sysfs(node, "device").trim_start_matches("0x").to_string();
    let (pci_vendor, pci_device) = pci_names(&vid, &did);
    let vendor = match vid.as_str() {
        "1002" => "AMD".to_string(),
        "10de" => "NVIDIA".to_string(),
        "8086" => "Intel".to_string(),
        _ => pci_vendor.as_deref().and_then(|v| v.split_whitespace().next()).unwrap_or(&vid).to_string(),
    };
    // "Navi 32 [Radeon RX 7700 XT / 7800 XT]" -> codename, model
    let (codename, model) = match pci_device.as_deref() {
        Some(d) if d.ends_with(']') && d.contains(" [") => {
            let i = d.find(" [").unwrap();
            (Some(d[..i].to_string()), Some(d[i + 2..d.len() - 1].to_string()))
        }
        Some(d) => (Some(d.to_string()), None),
        None => (None, None),
    };
    // Mesa: "Mesa Gallium driver X for AMD Radeon RX 7800 XT (radeonsi, ...)"
    if let Some(i) = va_vendor.find(" for ") {
        let rest = &va_vendor[i + 5..];
        let gpu = rest.split(" (").next().unwrap_or(rest);
        if !gpu.contains("Processor") {
            return gpu.to_string();
        }
        if let Some(c) = &codename {
            return format!("{vendor} {c} (integrated)"); // Mesa names APUs after the CPU
        }
    }
    match (model, codename) {
        (Some(m), _) => format!("{vendor} {m}"),
        (None, Some(c)) => format!("{vendor} {c}"),
        _ => format!("{vendor} {did}"),
    }
}

pub fn list() -> Vec<Gpu> {
    let mut out = Vec::new();
    for n in 128..192 {
        let node = format!("renderD{n}");
        let dev = format!("/dev/dri/{node}");
        if !Path::new(&dev).exists() {
            continue;
        }
        let pci = base(&fs::canonicalize(format!("/sys/class/drm/{node}/device")).unwrap_or_default());
        let by_path = format!("/dev/dri/by-path/pci-{pci}-render");
        let driver = base(&fs::canonicalize(format!("/sys/class/drm/{node}/device/driver")).unwrap_or_default());
        let (vendor, can_encode, reason) = match Display::open(&dev) {
            Err(_) => (String::new(), false, format!("no VA-API driver for {driver}")),
            Ok(d) => {
                let v = d.vendor();
                if d.h264_encoder().is_none() {
                    (v, false, "no VA-API H.264 encoder".into())
                } else if !d.can_convert() {
                    (v, false, "no VA-API video processor".into())
                } else {
                    (v, true, String::new())
                }
            }
        };
        out.push(Gpu {
            path: if Path::new(&by_path).exists() { by_path } else { dev },
            name: name(&node, &vendor),
            screens: connected_screens(&node),
            boot: sysfs(&node, "boot_vga") == "1",
            node,
            driver,
            pci,
            can_encode,
            reason,
        });
    }
    out
}

/// The GPU to encode on: `wanted` ("auto" or a path), or the best one.
pub fn pick(wanted: &str) -> Result<Gpu, String> {
    let gpus = list();
    if wanted != "auto" {
        let real = fs::canonicalize(wanted).map_err(|e| format!("{wanted}: {e}"))?;
        let g = gpus
            .into_iter()
            .find(|g| fs::canonicalize(&g.path).ok().as_ref() == Some(&real))
            .ok_or(format!("{wanted} is not a GPU render node"))?;
        return if g.can_encode { Ok(g) } else { Err(format!("{}: {}", g.name, g.reason)) };
    }
    gpus.into_iter()
        .filter(|g| g.can_encode)
        .max_by_key(|g| ((g.screens > 0) as u8) * 2 + g.boot as u8)
        .ok_or_else(|| "no GPU with a VA-API H.264 encoder".to_string())
}

pub fn to_json(gpus: &[Gpu]) -> String {
    let items: Vec<String> = gpus
        .iter()
        .map(|g| {
            format!(
                "{{\"path\": \"{}\", \"node\": \"{}\", \"name\": \"{}\", \"driver\": \"{}\", \"pci\": \"{}\", \
                 \"screens\": {}, \"boot\": {}, \"can_encode\": {}, \"reason\": \"{}\"}}",
                json_escape(&g.path),
                json_escape(&g.node),
                json_escape(&g.name),
                json_escape(&g.driver),
                json_escape(&g.pci),
                g.screens,
                g.boot,
                g.can_encode,
                json_escape(&g.reason)
            )
        })
        .collect();
    format!("[{}]", items.join(", "))
}
