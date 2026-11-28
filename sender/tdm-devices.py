#!/usr/bin/env python3
"""tdm-devices: attach the iMac's shared peripherals to this machine.

Runs as root next to tdm-send. While it runs it keeps this machine in sync
with what the iMac shares:
  * USB devices (ports, camera, microphone, Bluetooth controller) via USB/IP,
    using the kernel's vhci-hcd and the `usbip` tool;
  * the SD card and removable disks via NBD, as /dev/nbdN (`nbd-client`).
New devices are attached as they appear; everything is detached on exit.
"""

import argparse
import os
import re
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


def nbd_sync(host, connected):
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
            print(f"disk + {name} -> {dev}")
        else:
            print(f"disk ! {name}: {r.stderr.strip()}", file=sys.stderr)
    for name in list(connected):
        dev = connected[name]
        alive = os.path.exists(f"/sys/block/{os.path.basename(dev)}/pid")
        if name not in exports or not alive:
            run("nbd-client", "-d", dev)
            print(f"disk - {name} ({dev})")
            del connected[name]


def nbd_disconnect_all(connected):
    for name, dev in connected.items():
        subprocess.run(["sync"])
        run("nbd-client", "-d", dev)
        print(f"disk - {name} ({dev})")
    connected.clear()


# ------------------------------------------------------------------ main

def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--to", required=True, help="iMac IP address")
    p.add_argument("--no-usb", action="store_true")
    p.add_argument("--no-disks", action="store_true")
    p.add_argument("--interval", type=float, default=2.0)
    args = p.parse_args()

    if os.geteuid() != 0:
        sys.exit("tdm-devices needs root (USB/IP and NBD attach): run it with sudo")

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
    print(f"attaching peripherals shared by {args.to} (Ctrl+C to release them)")
    try:
        while not stop:
            if not args.no_usb:
                usb_sync(args.to, known)
            if not args.no_disks:
                nbd_sync(args.to, connected)
            for _ in range(int(args.interval * 10)):
                if stop:
                    break
                time.sleep(0.1)
    finally:
        if not args.no_disks:
            nbd_disconnect_all(connected)
        if not args.no_usb:
            usb_detach_all(args.to)


if __name__ == "__main__":
    main()
