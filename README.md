# target_mode

Target Display Mode for a 2014/2015 27-inch Retina 5K iMac: the iMac boots a
RAM-only Buildroot image from a USB stick and shows a GNOME virtual monitor
streamed from a Linux machine over Ethernet at 3840×2160 (the highest mode the
panel accepts under Linux; the iMac scales it to 5K). Design and phases:
[PLAN.md](PLAN.md).

## Layout

| Path | What |
|---|---|
| `br2-external/` | Buildroot external tree (defconfig, kernel fragment, overlay, image scripts) |
| `sender/tdm-send.py` | Sender: GNOME virtual monitor → low-delay H.264 (x264 4:4:4, or zero-copy VA-API via `sender/zerocopy/`) → RTP/UDP |
| `host/` | Desktop integration: "iMac Display" GNOME tile, systemd services, `install.sh` |
| `receiver/tdm/` | `tdm`: owns the screen, shows the "No signal" slate with the IP, starts the video receiver while a sender is present |
| `receiver/proto/rx-gst.sh` | Prototype video receiver (GStreamer), started by `tdm` until the C video path exists |
| `tools/` | Bring-up: `imac-probe.sh`, `make-bench-clips.sh`, `decode-bench.sh`, `sender-bench.sh` |

## Build the iMac image

```sh
make debug      # output/debug/images/tdm-imac.img  (SSH, modetest, ffmpeg, GStreamer)
make release    # output/release/images/tdm-imac.img
sudo dd if=output/debug/images/tdm-imac.img of=/dev/sdX bs=4M conv=fsync
```

Buildroot 2026.02.3 is downloaded into `buildroot/` on first use. The image is
a GPT disk with one FAT32 partition holding `EFI/BOOT/BOOTX64.EFI`: the kernel,
with the initramfs and command line built in.

## Boot the iMac into target mode

1. Plug in the stick and the Ethernet cable, then power on while holding **⌥ Option**.
2. Pick **EFI Boot**.
3. To return to macOS, restart: macOS stays the default startup disk.

The iMac is a DHCP client that keeps retrying in the background; it never
serves DHCP itself. The slate shows its address once it has one.

- **On a LAN:** the router assigns the address.
- **Direct cable:** set the sender's port to NetworkManager IPv4 "Shared to
  other computers"; the sender then serves DHCP and the iMac gets a
  `10.42.0.x` address. With "Link-Local Only" instead, the iMac falls back to
  a fixed `169.254.x.y` address derived from its MAC.

## What the screen shows

- **No sender:** a full-screen "No signal" slate with the iMac's IP address
  and the command to run on the sender. It shows "Waiting for network…"
  until an address is assigned.
- **Sender running:** `tdm-send` sends a heartbeat to UDP port 4999 four times
  a second; `tdm` switches to the video as soon as one arrives.
- **Signal lost:** 1.5 s without a heartbeat (sender stopped, cable pulled),
  or if the video receiver exits, and the slate is back.

The debug image also accepts SSH: `ssh root@<ip>` (no password). `tdm-off`
frees the display for manual tests (`modetest`, `rx-gst`), `tdm-on` restores
the slate. `/etc/tdm-rx` overrides the receiver command for a session, e.g.
`W=1280 H=800 exec rx-gst`.

Boot test on a PC: `tools/qemu-smoke.sh output/debug/images/tdm-imac.img`
boots the image through UEFI with SSH on `localhost:2222` and the tdm ports
forwarded, so `sender/tdm-send.py --test --to 127.0.0.1 --width 1280
--height 800` exercises the whole cycle.

## Sharing the iMac's peripherals

While a sender is connected, the iMac lends it its peripherals. `tdm` starts
`tdm-share` with the sender's address when heartbeats arrive and stops it
when the signal is lost; the devices then return to the iMac.

| iMac | Transport | On the sender |
|---|---|---|
| USB ports, internal USB camera/microphone, Bluetooth controller | USB/IP, TCP 3240 | Real USB devices (`tdm-devices`) |
| SD card, removable disks | NBD, TCP 10809, read-write | `/dev/nbdN`, mounted under `/run/media/<you>/iMac …` (`tdm-devices`) |
| Internal SSD/HDD (macOS) | NBD, **read-only** (enforced by the server) | `/dev/nbdN`, mounted read-only; APFS through `apfs-fuse` if installed |
| A partition you choose (`DISKS_RW`) | NBD, read-write | A read-write network drive |
| Speakers | RTP L16 48 kHz stereo, UDP 5010 | "iMac speakers" output (`tdm-send`) |
| HD Audio microphone | RTP L16, to the sender's UDP 5011 | "iMac microphone" input (`tdm-send`) |

- Only the connected sender's address can reach these ports (nftables).
- The iMac's internal disks are shared **read-only**: Linux has no reliable
  APFS write support and a bad write could break macOS. For a writable
  network drive on the internal SSD, create a separate exFAT or ext4
  partition from macOS's Disk Utility and list it in `DISKS_RW`; that disk is
  then shared only through that partition.
- The boot stick is never shared.
- `/etc/tdm-share.conf` can set `SHARE_USB`, `SHARE_DISKS`, `SHARE_AUDIO`
  (`yes`/`no`), `SHARE_INTERNAL` (`ro`/`no`), `USB_EXCLUDE="vid:pid ..."` and
  `DISKS_RW="/dev/sdXN ..."`. The image is RAM-only, so for now set it per
  session over SSH.
- macOS volumes: install `apfs-fuse` on the sender to browse them. FileVault
  volumes need their password and are not mounted automatically. A Fusion
  Drive spans two disks; mount it by hand with `apfs-fuse` and both
  `/dev/nbdN` devices.
- `tdm-share status` on the iMac lists what is shared.
- The Bluetooth controller moves to the sender: pair the Magic Keyboard,
  Trackpad or Mouse with the sender once while connected. Apple controllers
  start in HID proxy mode; the sender's BlueZ `hid2hci` udev rule switches
  them to plain Bluetooth.
- Everything shares the gigabit link with the video. Large disk copies slow
  the picture down.

On the sender:

```sh
sender/tdm-send.py --to <imac-ip> --devices   # video + audio + USB + disks
sudo sender/tdm-devices.py --to <imac-ip>     # USB + disks on their own
```

Sender packages (Fedora): `usbip` and `nbd`, plus the
`vhci-hcd` and `nbd` kernel modules, which the Fedora kernel ships. The
firewall must accept UDP 5011 from the iMac for the microphone, e.g.
`sudo firewall-cmd --zone=trusted --add-source=<imac-ip>`.

## Phase 0 on the iMac (debug image)

```sh
# on the sender
tools/make-bench-clips.sh bench-clips 10
scp -r bench-clips root@<imac-ip>:/tmp/
ssh root@<imac-ip> 'imac-probe > /tmp/probe.txt; decode-bench /tmp/bench-clips'
scp root@<imac-ip>:/tmp/probe.txt .
```

`decode-bench.sh` prints the frame rate per codec for the full frame and for
the four quadrants decoded in parallel. 60 or more in the quadrant column means
5K60 is reachable.

## Use it from GNOME

```sh
host/install.sh     # on the host (not in the distrobox); asks for sudo once
```

It installs a Quick Settings tile, **iMac Display**:

- click it to extend the desktop to the iMac. The sender (`tdm-send.service`,
  a user service running inside the distrobox) finds the iMac by itself: the
  iMac broadcasts `TDM-HERE <ip>` on UDP 4996 every second. When the iMac
  goes away (rebooted into macOS) the virtual monitor is removed and the
  sender waits for it to come back;
- the menu picks the encoder: Automatic (the default), one of the machine's
  GPUs (zero-copy, lowest latency) or CPU x264 4:4:4 (sharpest text). Every
  GPU is listed; one that cannot encode is greyed out with the reason (e.g.
  NVIDIA's driver has no VA-API encoder). Automatic uses a GPU whose VA-API
  driver encodes H.264 (AMD, Intel), preferring the one driving the screens,
  and x264 otherwise. `tdm-send.py --list-gpus` prints the same list;
- "Share iMac USB devices and disks" attaches them while streaming
  (`tdm-devices@<ip>.service`, root).

While the GPU encoder streams, `tdm-gpu-boost@<render node>.service` keeps
that GPU at full clock (amdgpu: video engine clocks; Intel i915/xe: minimum
GT frequency at RP0). Left to power management, the encoder sleeps between
frames: on a Radeon RX 7800 XT a 4K frame then takes 16–28 ms instead of
about 7 ms. A polkit rule
(`/etc/polkit-1/rules.d/50-tdm.rules`) lets the tile start and stop these two
root services, and nothing else, without a password.

Logs: `journalctl --user -u tdm-send`, `journalctl -u 'tdm-devices@*'`.

## Stream from a terminal

```sh
sender/tdm-send.py                             # finds the iMac and a GPU encoder by itself
sender/tdm-send.py --to <imac-ip> --encoder vaapi --stats
sender/tdm-send.py --to <imac-ip> --test       # test pattern
```

Sender dependencies, Ubuntu 24.04 (the dev container, tested):
`python3-gi gir1.2-gstreamer-1.0 gstreamer1.0-plugins-{base,good,bad,ugly}
gstreamer1.0-pipewire`; for `sender/zerocopy`: `libpipewire-0.3-dev
libavcodec-dev libavfilter-dev libva-dev libgbm-dev libegl-dev libdrm-dev`
and Mesa's VA driver.
