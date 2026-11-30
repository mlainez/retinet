<p align="center"><img src="docs/images/logo.png" alt="Retinet" width="480"></p>

<p align="center"><b>Turn a Retina 5K iMac into a network monitor for your Linux desktop.</b></p>

Apple dropped Target Display Mode with the Retina iMacs: their beautiful
27-inch panels cannot take a video input. Retinet gives them one over
Ethernet. The iMac boots a small Linux system from a USB stick, runs entirely
from RAM, and becomes an extra monitor of a GNOME desktop on another
computer, with **16–18 ms** of end-to-end latency. Its speakers, microphone,
camera, USB ports, SD card and macOS disk are lent to that computer while it
streams. When no Linux computer is streaming, iPhones, iPads and Macs can
mirror their screen to it with AirPlay.

The macOS installation is never modified: remove the stick and restart, and
the iMac is a Mac again.

![The iMac waiting for a computer](docs/images/slate.png)

## Features

- **Extended desktop**: GNOME treats the iMac as a real monitor (3840×2160
  at 60 Hz, scale 150 %). Drag windows to it, arrange it in Settings.
- **Low latency**: zero-copy hardware H.264 encoding on the sender's GPU,
  decoding sliced across the iMac's four cores, immediate page flips, and
  a hardware cursor that moves independently of the video.
- **One click**: an *iMac Display* tile in GNOME's Quick Settings finds the
  iMac on the network by itself, starts and stops everything.
- **Peripherals**: the iMac's USB devices (camera, Bluetooth, keyboard,
  trackpad, anything plugged into its ports) appear on the Linux computer
  as local USB devices; its speakers and microphone as *iMac speakers* and
  *iMac microphone*; its macOS disk (read-only, Fusion Drives included) and
  SD card in the file manager.
- **Brightness**: a slider in the tile sets the iMac's backlight.
- **AirPlay**: Screen Mirroring from an iPhone, iPad or Mac, with sound,
  while no Linux computer streams.
- **Power button**: a short press shuts the iMac down cleanly.

## What you need

| | Tested | Should work | Not supported |
|---|---|---|---|
| **iMac** | 27-inch Retina 5K, late 2014 (iMac15,1) | 27-inch Retina 5K, late 2015 (iMac17,1) | Later iMacs, non-Retina iMacs (which have real Target Display Mode) |
| **Linux computer** | GNOME 51 on Wayland (Fedora-based), AMD Radeon RX 7800 XT | GNOME 49–51 with any GPU that has a VA-API H.264 encoder (AMD, Intel) | NVIDIA's proprietary driver (no VA-API encoder), X11 sessions, other desktops |
| **Network** | Gigabit Ethernet, same LAN | A direct cable between the two | Wi‑Fi |

Plus a USB stick of at least 512 MB.

## Quick start

### 1. Write the stick

Download `retinet-imac-<version>.img.xz` from the
[latest release](https://github.com/mlainez/retinet/releases/latest) and
write it to the stick with GNOME Disks (*Restore Disk Image*), balenaEtcher,
or:

```sh
xz -dc retinet-imac-0.1.0.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress
```

Replace `/dev/sdX` with the stick (check with `lsblk`): everything on it is
erased.

### 2. Boot the iMac from it

1. Plug the stick and an Ethernet cable into the iMac.
2. Power it on while holding **⌥ Option**, and pick **EFI Boot**.
3. After a few seconds the iMac shows *No signal* and its IP address.

macOS stays the default startup disk: restart without the stick (or without
holding Option) to get macOS back.

### 3. Install the sender on the Linux computer

```sh
git clone https://github.com/mlainez/retinet
retinet/host/install.sh
```

The installer builds the sender, installs the Quick Settings tile and two
small system services, and asks for your password once. Building needs
Rust 1.89 or newer (`cargo`; use [rustup](https://rustup.rs/) if your
distribution's is older), `clang`, `pkg-config` and the libva and PipeWire
development files:

- Fedora: `sudo dnf install cargo clang pkgconf-pkg-config libva-devel pipewire-devel`
- Debian, Ubuntu: `sudo apt install cargo clang pkg-config libva-dev libpipewire-0.3-dev`
- Immutable systems (Silverblue, Bluefin, …): install them in a
  [distrobox](https://distrobox.it/); the installer finds it and builds
  there.

Then **log out and back in** once, so GNOME loads the tile.

### 4. Use it

Open Quick Settings and click **iMac Display**. Within a few seconds the iMac
shows your desktop. Its menu has:

- **Brightness** of the iMac's panel.
- **Encoder**: *Automatic* or a specific GPU; GPUs that cannot encode are
  listed with the reason.
- **Share iMac USB devices and disks**: lends the iMac's peripherals (see
  below).

Click the tile again to stop. Arrange the iMac relative to your other
monitors in GNOME Settings → Displays, like any monitor.

## AirPlay

While the *No signal* screen shows, the iMac is an AirPlay receiver named
**iMac**: on an iPhone or iPad, Control Center → Screen Mirroring → iMac; on
a Mac, Control Center → Screen Mirroring. The picture is scaled to fill the
panel and the sound plays on the iMac's speakers. A Linux computer that
starts streaming takes over; AirPlay comes back a few seconds after it stops.

- The device must be on the same network as the iMac.
- **Protected video** (the Apple TV app, Netflix, Disney+, …) is only sent to
  receivers certified by Apple; those apps mirror their sound only. Watch
  such services in a browser on the Linux computer and stream that instead.
- Use Screen Mirroring: the AirPlay button inside video apps is not
  supported.

## Sharing the iMac's peripherals

With **Share iMac USB devices and disks** on, while it streams:

| On the iMac | On the Linux computer |
|---|---|
| USB devices: camera, Bluetooth controller, keyboard, trackpad, anything plugged into its ports | Real USB devices (USB/IP) |
| macOS disk, Fusion Drive included | *Macintosh HD* in the file manager, read-only |
| SD card | *SD Card* in the file manager |
| Speakers | *iMac speakers* sound output |
| Microphone | *iMac microphone* sound input |

Everything returns to the iMac when the stream stops. The USB stick Retinet
booted from is never shared. Only the computer that streams can reach these
services. Large file copies share the gigabit link with the video and slow
the picture down while they run.

## Settings

The iMac reads `retinet.conf` from the stick at boot. Plug the stick into
any computer, open the *RETINET* drive and edit the file: it lists every
setting with its default.

| Setting | Default | |
|---|---|---|
| `AIRPLAY` | `yes` | `no` turns AirPlay off |
| `AIRPLAY_NAME` | `iMac` | Name in the Screen Mirroring list |
| `AIRPLAY_PASSWORD` | empty | Password AirPlay clients must enter |
| `SHARE_USB`, `SHARE_DISKS`, `SHARE_AUDIO` | `yes` | What the iMac lends |
| `SHARE_INTERNAL` | `ro` | `no` keeps the macOS disk private |
| `USB_EXCLUDE` | empty | USB devices (`vendor:product`) kept on the iMac |

Sender options (resolution, quality, …) are listed by
`~/.local/lib/tdm/tdm-send --help`; put them in `TDM_ARGS=` in
`~/.config/tdm/sender.env`.

## Troubleshooting

| Problem | What to check |
|---|---|
| The tile keeps *Searching…* | Both machines on the same network; the iMac broadcasts on UDP 4996, which the installer opens in firewalld. Other firewalls: allow UDP 4996 and 5011 in. |
| The tile says *Failed* | `journalctl --user -u tdm-send` |
| USB devices or disks missing | `journalctl -u 'tdm-devices@*'`; the `vhci-hcd` kernel module must be available on the Linux computer |
| The iMac is not in the iPhone's Screen Mirroring list | Same network as the iMac; some routers block mDNS between Wi‑Fi and Ethernet, or on guest networks |
| AirPlay app shows a black picture | The app's video is DRM-protected (see AirPlay) |

## Limits

- **3840×2160, not 5120×2880**: under Linux the panel's controller stays in
  its single-link mode. Native 5K needs the second DisplayPort link of the
  panel brought up; see the amd-gfx series *"drm/amd: Enable 2x1 tiled
  display support on Apple Intel Retina iMacs"*.
- One Linux computer at a time.
- Anyone on the network can stream to the iMac or mirror to it; set an
  AirPlay password on shared networks.
- No CPU encoder yet: the sender needs a GPU with a VA-API H.264 encoder.

## Documentation

- [How it works](docs/architecture.md): components, protocol, latency.
- [Building](docs/building.md): building the iMac image and the sender,
  testing in QEMU, updating a stick in place.
- [Changelog](CHANGELOG.md)

## Credits

Retinet is built on [Buildroot](https://buildroot.org/), the Linux kernel
(amdgpu, USB/IP, ksmbd), [FFmpeg](https://ffmpeg.org/),
[Mesa](https://mesa3d.org/), [UxPlay](https://github.com/FDH2/UxPlay) for
AirPlay and [linux-apfs-rw](https://github.com/linux-apfs/linux-apfs-rw)
for the macOS disk.

## License

Retinet's own code is under the [MIT license](LICENSE). The iMac image also
contains third-party software under its own licenses (GPL-2.0 for the
kernel, GPL-3.0 for UxPlay, …); `make legal-info` in a build tree collects
their sources and license texts.

iMac, Retina, AirPlay, macOS, iPhone and iPad are trademarks of Apple Inc.
Retinet is an independent project, not affiliated with or endorsed by Apple.
