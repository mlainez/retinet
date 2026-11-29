# target_mode

Target Display Mode for a 2014/2015 27-inch Retina 5K iMac: the iMac boots a
RAM-only Buildroot image from a USB stick and becomes an extra monitor of a
GNOME desktop on another Linux machine, over Ethernet, at 3840×2160 (the
highest mode the panel offers under Linux; the iMac scales it to 5K). Its
speakers, microphone, camera, USB ports, Bluetooth, SD card and macOS disk
are lent to that machine while it streams. While no Linux machine streams,
iPhones, iPads and Macs can mirror their screen to it with AirPlay. Design
and phases: [PLAN.md](PLAN.md).

## Layout

| Path | What |
|---|---|
| `rust/tdm-send/` | Sender: GNOME virtual monitor → zero-copy VA-API H.264 → RTP/UDP; pointer, audio, discovery |
| `rust/tdm-helper/` | Root helper on the sender: the iMac's USB devices (USB/IP), GPU clock boost |
| `rust/tdm-rx/` | Video receiver on the iMac: RTP → libavcodec → KMS, hardware cursor |
| `host/` | Desktop integration: "iMac Display" GNOME tile, systemd services, polkit rule, `install.sh` |
| `receiver/tdm/` | `tdm` on the iMac: the "No signal" slate, starts the receiver and the sharing while a sender is present, AirPlay while none is |
| `br2-external/` | Buildroot external tree: defconfig, kernel fragment, overlay (`tdm-share`, `tdm-airplay`), packages (UxPlay among them) |
| `tools/` | Bring-up: probes, decode benchmarks, QEMU boot test |

## Build the iMac image

```sh
make debug      # output/debug/images/tdm-imac.img  (SSH, modetest, ffmpeg)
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

## Use it from GNOME

```sh
host/install.sh     # on the host, not in a container; asks for sudo once
```

It builds `tdm-send` and `tdm-helper` (natively, or in a distrobox when the
host lacks cargo or the libva/PipeWire headers) and installs a Quick Settings
tile, **iMac Display**:

- **Click it** to extend the desktop to the iMac. The sender finds the iMac by
  itself (the iMac broadcasts `TDM-HERE <ip>` on UDP 4996). When the iMac goes
  away (rebooted into macOS), the virtual monitor is removed and the sender
  waits for it to come back.
- **Encoder:** Automatic, or one of the machine's GPUs. Every GPU is listed;
  one that cannot encode is greyed out with the reason (NVIDIA's driver has
  no VA-API encoder). Automatic prefers the GPU driving the screens.
- **Share iMac USB devices and disks:** see below.
- **Brightness slider:** the iMac's backlight while it streams (5–100 %).
  The level is kept in `~/.config/tdm/brightness` and sent with every
  heartbeat, so it survives a reboot of either machine; the iMac returns
  to its own level when the stream stops.

The sender needs only glibc, PipeWire, libva and libdrm at run time.

## Sharing the iMac's peripherals

While a sender streams, `tdm` runs `tdm-share` on the iMac with the sender's
address; everything returns to the iMac when the signal is lost. Only the
sender's address can reach these ports (nftables).

| iMac | Transport | On the sender |
|---|---|---|
| USB ports, camera (with its microphone), Bluetooth controller, keyboard, trackpad, USB sticks | USB/IP, TCP 3240 | Real USB devices (`tdm-helper`, root, through the tile) |
| macOS disk (Fusion Drive included) | SMB share "Macintosh HD", **read-only** | Mounted by the tile through GVfs, in the Files sidebar |
| SD card | SMB share "SD Card", read-write | Same |
| Speakers | RTP L16 48 kHz stereo, UDP 5010 | "iMac speakers" output |
| HD Audio microphone | RTP L16, to the sender's UDP 5011 | "iMac microphone" input |

- The iMac reads its own disks: the macOS data volume through the APFS
  module, mounted read-only (Linux has no reliable APFS write support), and
  serves them with the kernel's SMB server (ksmbd) as guest shares. Nothing
  beyond GNOME's SMB support is needed on the sender.
- The boot stick is never shared.
- `/etc/tdm-share.conf` can set `SHARE_USB`, `SHARE_DISKS`, `SHARE_AUDIO`
  (`yes`/`no`), `SHARE_INTERNAL` (`ro`/`no`) and `USB_EXCLUDE="vid:pid ..."`.
  The image is RAM-only, so for now set it per session over SSH.
- `tdm-share status` on the iMac lists what is shared.
- Everything shares the gigabit link with the video: large file copies slow
  the picture down.

## AirPlay from an iPhone, iPad or Mac

While the slate shows, the iMac is an AirPlay receiver named **iMac**: on
the iPhone, Control Center → Screen Mirroring → iMac. The picture fills the
panel (letterboxed when the aspect ratio differs) and the sound plays on
the iMac's speakers. A Linux sender starting to stream takes over; AirPlay
returns a few seconds after it stops.

- `tdm` runs `tdm-airplay` ([UxPlay](https://github.com/FDH2/UxPlay)).
  UxPlay decrypts the mirrored H.264 and forwards it as RTP on
  127.0.0.1:5200 to a `tdm-rx`, the same renderer as for Linux senders.
- The iPhone must be on the same network as the iMac (mDNS, avahi).
- **DRM-protected video** (Apple TV app, Netflix, Disney+, ...) is not sent
  to receivers Apple has not certified: those apps mirror their sound
  only. Play such services in a browser on the Linux machine and stream
  that instead.
- The AirPlay button inside apps (non-mirroring video) is not supported;
  use Screen Mirroring.
- `/etc/tdm-airplay.conf` can set `AIRPLAY=no`, `AIRPLAY_NAME` and
  `AIRPLAY_PASSWORD`. Anyone on the network can mirror otherwise.

## Latency

Measured on the iMac (Radeon R9 M290-class) with a Radeon RX 7800 XT sender,
from GNOME handing a frame over to its page flip on the iMac, with a video
playing: **16–18 ms** at up to 60 fps. `tdm-rx` logs the breakdown (capture →
arrival → decoded → on screen) every 5 s to `/tmp/tdm-rx.log`; the clocks of
the two machines are matched over UDP PORT-5.

- The sender encodes in about 6.5 ms (GPU clock boost on, see below).
- CAVLC instead of CABAC: the iMac's CPU decodes a 200 KB frame in 5 ms
  instead of 9 ms (`tdm-send --cabac` for the smaller stream).
- Page flips do not wait for vblank: 4.5 ms instead of 13–18 ms from decoded
  to on screen (`TDM_TEARING=0` in the receiver's environment to wait).

While it streams, `tdm-gpu-boost@<render node>.service` keeps the encoding
GPU at full clock (amdgpu: video engine clocks; Intel i915/xe: minimum GT
frequency at RP0). Left to power management, the encoder sleeps between
frames, and a 4K frame takes 16–28 ms instead of about 7 ms on a 7800 XT. A
polkit rule (`/etc/polkit-1/rules.d/50-tdm.rules`) lets the tile start and
stop the two root services, and nothing else, without a password.

Logs: `journalctl --user -u tdm-send`, `journalctl -u 'tdm-devices@*'`.

## From a terminal

```sh
~/.local/lib/tdm/tdm-send --stats              # finds the iMac and a GPU by itself
~/.local/lib/tdm/tdm-send --to <imac-ip> --device /dev/dri/renderD128
~/.local/lib/tdm/tdm-send --list-gpus           # what the tile's menu shows
~/.local/lib/tdm/tdm-send --selftest bars.h264  # encode colour bars, no network
```

The debug image accepts SSH: `ssh root@<ip>` (no password). `tdm-off` frees
the display for manual tests (`modetest`), `tdm-on` restores the slate.

## Limits

- No CPU encoder yet: a machine without a VA-API H.264 encoder (NVIDIA's
  driver) cannot send.
- 3840×2160 only: the panel's controller stays in its single-link mode under
  Linux. Native 5120×2880 needs a vendor DPCD write and two tiled links; see
  the amd-gfx series "drm/amd: Enable 2x1 tiled display support on Apple
  Intel Retina iMacs".

## Phase 0 on the iMac (debug image)

```sh
tools/make-bench-clips.sh bench-clips 10
scp -r bench-clips root@<imac-ip>:/tmp/
ssh root@<imac-ip> 'imac-probe > /tmp/probe.txt; decode-bench /tmp/bench-clips'
```

`decode-bench.sh` prints the frame rate per codec for the full frame and for
the four quadrants decoded in parallel.
