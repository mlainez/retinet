#!/usr/bin/env python3
"""tdm-devices: attach the iMac's shared peripherals to this machine.

Runs as root next to tdm-send. While it runs it keeps this machine in sync
with what the iMac shares:
  * USB devices (ports, camera, microphone, Bluetooth controller) via USB/IP,
    using the kernel's vhci-hcd and the `usbip` tool;
  * the SD card and removable disks (read-write) and the iMac's internal disks
    (read-only) via NBD, as /dev/nbdN (`nbd-client`), with their filesystems
    mounted under /run/media/<user>/ (APFS through apfs-fuse when installed).
New devices are attached as they appear; everything is unmounted and
detached on exit.
"""

import argparse
import json
import os
import pwd
import re
import shutil
import signal
import subprocess
import sys
import time

USBIP_PORT = 3240


def run(*cmd, check=False):
    return subprocess.run(cmd, capture_output=True, text=True, check=check)


def modprobe(module, *params):
    r = run("modprobe", module, *params)
    if r.returncode != 0:
        print(f"tdm-devices: modprobe {module} failed: {r.stderr.strip()}", file=sys.stderr)


# ---------------------------------------------------------------- USB/IP

LIST_RE = re.compile(r"^\s+(\d+-[\d.]+):\s+(.*)$")
PORT_RE = re.compile(r"^Port (\d+):")
URL_RE = re.compile(r"usbip://([\d.]+):\d+/(\S+)")


def usb_remote(host):
    """{busid: description} of the devices the iMac exports."""
    r = run("usbip", "list", "-r", host)
    if r.returncode != 0:
        return None
    devs = {}
    for line in r.stdout.splitlines():
        m = LIST_RE.match(line)
        if m:
            devs[m.group(1)] = m.group(2).strip()
    return devs


def usb_attached(host):
    """{busid: vhci port} of the devices attached from this host."""
    r = run("usbip", "port")
    attached, port = {}, None
    for line in r.stdout.splitlines():
        m = PORT_RE.match(line.strip())
        if m:
            port = m.group(1)
            continue
        m = URL_RE.search(line)
        if m and m.group(1) == host and port is not None:
            attached[m.group(2)] = port
    return attached


def usb_sync(host, known):
    remote = usb_remote(host)
    if remote is None:
        return
    attached = usb_attached(host)
    for busid, desc in remote.items():
        if busid in attached:
            continue
        r = run("usbip", "attach", "-r", host, "-b", busid)
        if r.returncode == 0:
            print(f"usb  + {busid:8} {desc}")
            known[busid] = desc
        elif busid not in known:
            # Already used by another client, or attaching failed.
            print(f"usb  ! {busid:8} {desc}: {r.stderr.strip()}", file=sys.stderr)
            known[busid] = desc
    for busid, port in attached.items():
        if busid not in remote:
            run("usbip", "detach", "-p", port)
            print(f"usb  - {busid:8} {known.pop(busid, '')}")


def usb_detach_all(host):
    for busid, port in usb_attached(host).items():
        run("usbip", "detach", "-p", port)
        print(f"usb  - {busid}")


# ----------------------------------------------------------------- mount

class Mounter:
    """Mounts the filesystems of attached NBD disks for the invoking user under
    /run/media/<user>/, where file managers list them. Read-only exports (the
    iMac's internal disks) are mounted read-only without journal replay."""

    def __init__(self):
        user = os.environ.get("TDM_USER") or os.environ.get("SUDO_USER") or "root"
        pw = pwd.getpwnam(user)
        self.uid, self.gid = pw.pw_uid, pw.pw_gid
        self.base = f"/run/media/{user}"
        self.mounts = {}  # export -> [(mountpoint, is_fuse)]

    def _target(self, label):
        name = re.sub(r"[^\w .-]", "_", f"iMac {label}").strip()
        path, n = os.path.join(self.base, name), 2
        while os.path.exists(path):
            path, n = os.path.join(self.base, f"{name} {n}"), n + 1
        return path

    def mount_all(self, export, dev, readonly):
        run("udevadm", "settle", "-t", "5")
        r = run("lsblk", "-J", "-o", "PATH,FSTYPE,LABEL", dev)
        if r.returncode != 0:
            return
        for part in json.loads(r.stdout)["blockdevices"]:
            entries = [part] + part.get("children", [])
            for e in entries:
                if e.get("fstype"):
                    self._mount(export, e["path"], e["fstype"], e.get("label") or
                                os.path.basename(e["path"]), readonly)

    def _mount(self, export, path, fstype, label, readonly):
        mp = self._target(label)
        os.makedirs(mp, exist_ok=True)
        ids = f"uid={self.uid},gid={self.gid}"
        ro = ["ro"] if readonly else []
        fuse = False
        if fstype == "apfs":
            if not shutil.which("apfs-fuse"):
                print(f"disk ! {path}: APFS, install apfs-fuse to browse it (read-only)")
                os.rmdir(mp)
                return
            cmd = ["apfs-fuse", "-o", f"allow_other,{ids}", path, mp]
            fuse = True
        elif fstype in ("vfat", "exfat", "ntfs", "ntfs3"):
            opts = ro + [ids, "umask=022"]
            cmd = ["mount", "-t", "ntfs3" if fstype == "ntfs" else fstype,
                   "-o", ",".join(opts), path, mp]
        else:
            opts = list(ro)
            if readonly and fstype in ("ext3", "ext4"):
                opts.append("noload")
            elif readonly and fstype == "xfs":
                opts.append("norecovery")
            elif readonly and fstype == "btrfs":
                opts.append("rescue=nologreplay")
            cmd = ["mount", "-t", fstype] + (["-o", ",".join(opts)] if opts else []) + [path, mp]
        r = subprocess.run(cmd, capture_output=True, text=True, stdin=subprocess.DEVNULL)
        if r.returncode != 0:
            print(f"disk ! {path} ({fstype}): {r.stderr.strip() or 'mount failed'}")
            os.rmdir(mp)
            return
        self.mounts.setdefault(export, []).append((mp, fuse))
        print(f"disk   {path} ({fstype}{', read-only' if readonly else ''}) -> {mp}")

    def unmount(self, export):
        for mp, fuse in reversed(self.mounts.pop(export, [])):
            cmd = ["fusermount", "-u", mp] if fuse else ["umount", mp]
            if subprocess.run(cmd, capture_output=True).returncode != 0:
                subprocess.run(["umount", "-l", mp], capture_output=True)
            try:
                os.rmdir(mp)
            except OSError:
                pass


# ------------------------------------------------------------------- NBD

def nbd_remote(host):
    r = run("nbd-client", "-l", host)
    if r.returncode != 0:
        return []
    return [l.strip() for l in r.stdout.splitlines()
            if re.fullmatch(r"[A-Za-z0-9._-]+", l.strip())]


def nbd_free_device():
    for i in range(int(open("/sys/module/nbd/parameters/nbds_max").read())):
        if not os.path.exists(f"/sys/block/nbd{i}/pid"):
            return f"/dev/nbd{i}"
    return None


def nbd_readonly(dev):
    try:
        return open(f"/sys/block/{os.path.basename(dev)}/ro").read().strip() == "1"
    except OSError:
        return False


def nbd_sync(host, connected, mounter):
    exports = nbd_remote(host)
    for name in exports:
        if name in connected:
            continue
        dev = nbd_free_device()
        if not dev:
            print("nbd  ! no free /dev/nbdN", file=sys.stderr)
            return
        r = run("nbd-client", host, "-N", name, dev)
        if r.returncode == 0:
            connected[name] = dev
            ro = nbd_readonly(dev)
            print(f"disk + {name} -> {dev}{' (read-only)' if ro else ''}")
            if mounter:
                mounter.mount_all(name, dev, ro)
        else:
            print(f"disk ! {name}: {r.stderr.strip()}", file=sys.stderr)
    for name in list(connected):
        dev = connected[name]
        alive = os.path.exists(f"/sys/block/{os.path.basename(dev)}/pid")
        if name not in exports or not alive:
            if mounter:
                mounter.unmount(name)
            run("nbd-client", "-d", dev)
            print(f"disk - {name} ({dev})")
            del connected[name]


def nbd_disconnect_all(connected, mounter):
    subprocess.run(["sync"])
    for name, dev in connected.items():
        if mounter:
            mounter.unmount(name)
        run("nbd-client", "-d", dev)
        print(f"disk - {name} ({dev})")
    connected.clear()


# ------------------------------------------------------------------ main

def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--to", required=True, help="iMac IP address")
    p.add_argument("--no-usb", action="store_true")
    p.add_argument("--no-disks", action="store_true")
    p.add_argument("--no-mount", action="store_true",
                   help="attach disks as /dev/nbdN without mounting their filesystems")
    p.add_argument("--interval", type=float, default=2.0)
    args = p.parse_args()

    if os.geteuid() != 0:
        sys.exit("tdm-devices needs root (USB/IP and NBD attach): run it with sudo")
    if not args.no_usb and not shutil.which("usbip"):
        print("tdm-devices: usbip is not installed, USB devices stay on the iMac",
              file=sys.stderr)
        args.no_usb = True
    if not args.no_disks and not shutil.which("nbd-client"):
        print("tdm-devices: nbd-client is not installed, disks stay on the iMac", file=sys.stderr)
        args.no_disks = True
    if args.no_usb and args.no_disks:
        sys.exit("tdm-devices: nothing to attach")

    if not args.no_usb:
        modprobe("vhci-hcd")
    if not args.no_disks:
        modprobe("nbd", "max_part=16")
        if open("/sys/module/nbd/parameters/max_part").read().strip() == "0":
            print("tdm-devices: nbd is loaded with max_part=0, partitions on shared disks "
                  "will not appear; reload it with `modprobe -r nbd; modprobe nbd max_part=16`",
                  file=sys.stderr)

    stop = False

    def on_signal(*_):
        nonlocal stop
        stop = True

    signal.signal(signal.SIGINT, on_signal)
    signal.signal(signal.SIGTERM, on_signal)

    known, connected = {}, {}
    mounter = None if args.no_mount or args.no_disks else Mounter()
    print(f"attaching peripherals shared by {args.to} (Ctrl+C to release them)")
    try:
        while not stop:
            if not args.no_usb:
                usb_sync(args.to, known)
            if not args.no_disks:
                nbd_sync(args.to, connected, mounter)
            for _ in range(int(args.interval * 10)):
                if stop:
                    break
                time.sleep(0.1)
    finally:
        if not args.no_disks:
            nbd_disconnect_all(connected, mounter)
        if not args.no_usb:
            usb_detach_all(args.to)


if __name__ == "__main__":
    main()
