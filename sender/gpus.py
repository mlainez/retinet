"""The machine's GPUs and whether they can encode the iMac stream.

tdm-zerocopy --list reports each render node's VA-API encoders, connected
screens and driver description; this adds a readable name and a stable
path (/dev/dri/by-path/pci-...-render, which survives render node
renumbering between boots).
"""

import os
import re
import subprocess

VENDORS = {"1002": "AMD", "10de": "NVIDIA", "8086": "Intel"}
PCI_IDS = ("/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids")


def _pci_names(vendor, device):
    """(vendor name, device name) from pci.ids, or None for unknown parts."""
    for path in PCI_IDS:
        try:
            f = open(path, encoding="utf-8", errors="replace")
        except OSError:
            continue
        with f:
            vname = None
            for line in f:
                if line.startswith("#") or not line.strip():
                    continue
                if not line.startswith("\t"):
                    if vname is not None:
                        break
                    if line.startswith(vendor + "  "):
                        vname = line[len(vendor) + 2:].strip()
                elif vname is not None and line.startswith("\t" + device + "  "):
                    return vname, line[len(device) + 3:].strip()
            if vname is not None:
                return vname, None
    return None, None


def _sysfs(node, name):
    try:
        with open(f"/sys/class/drm/{node}/device/{name}") as f:
            return f.read().strip()
    except OSError:
        return ""


def _name(node, va_description):
    vendor_id = _sysfs(node, "vendor").removeprefix("0x")
    device_id = _sysfs(node, "device").removeprefix("0x")
    vendor = VENDORS.get(vendor_id)
    pci_vendor, pci_device = _pci_names(vendor_id, device_id)
    vendor = vendor or (pci_vendor or vendor_id).split()[0]
    # "Navi 32 [Radeon RX 7700 XT / 7800 XT]" -> codename "Navi 32", model
    codename, model = pci_device, None
    m = re.match(r"(.*?)\s*\[(.*)\]$", pci_device or "")
    if m:
        codename, model = m.group(1), m.group(2)
    # Mesa: "Mesa Gallium driver X for AMD Radeon RX 7800 XT (radeonsi, ...)"
    m = re.search(r" for (.+?) \(", va_description)
    if m and "Processor" not in m.group(1):
        return m.group(1)
    if m and codename:  # integrated GPUs: Mesa names the CPU
        return f"{vendor} {codename} (integrated)"
    if model:
        return f"{vendor} {model}"
    return f"{vendor} {codename or device_id}"


def list_gpus(helper, codec="h264"):
    r = subprocess.run([helper, "--list"], capture_output=True, text=True)
    gpus = []
    for line in r.stdout.splitlines():
        fields = line.split("\t")
        if len(fields) != 6:
            continue
        path, h264, hevc, screens, boot, va = fields
        node = os.path.basename(path)
        pci = os.path.basename(os.path.realpath(f"/sys/class/drm/{node}/device"))
        by_path = f"/dev/dri/by-path/pci-{pci}-render"
        driver = os.path.basename(os.path.realpath(f"/sys/class/drm/{node}/device/driver"))
        can = (h264 if codec == "h264" else hevc) == "1"
        if can:
            reason = ""
        elif not va:
            reason = f"no VA-API driver for {driver}"
        else:
            reason = f"no VA-API {codec.upper()} encoder"
        gpus.append({
            "path": by_path if os.path.exists(by_path) else path,
            "node": node,
            "name": _name(node, va),
            "driver": driver,
            "pci": pci,
            "screens": int(screens),
            "boot": boot == "1",
            "can_encode": can,
            "reason": reason,
        })
    return gpus
