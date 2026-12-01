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
  *iMac microphone*; its disks (macOS, Windows, Linux) and SD card in the
  file manager, writable where Linux can write them safely.
- **Brightness**: a slider in the tile sets the iMac's backlight.
- **AirPlay**: Screen Mirroring from an iPhone, iPad or Mac, with sound,
  while no Linux computer streams.
- **Power button**: a short press shuts the iMac down cleanly.

## What you need

| | Tested | Should work | Not supported |
|---|---|---|---|
| **iMac** | 27-inch Retina 5K, late 2014 (iMac15,1) | 27-inch Retina 5K, late 2015 (iMac17,1) | Later iMacs, non-Retina iMacs (which have real Target Display Mode) |
| **Linux computer** | GNOME 51 on Wayland (Fedora-based): a desktop with an AMD Radeon RX 7800 XT, and a Framework Laptop 13 with an Intel Core i7-1370P (Iris Xe graphics) | GNOME 49–51 with any other GPU that has a VA-API H.264 encoder (AMD, Intel) | NVIDIA's proprietary driver (no VA-API encoder), X11 sessions, other desktops |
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
2. Power it on while holding **⌥ Option**, and pick **Retinet** (the stick).
3. After a few seconds the iMac shows *No signal* and its IP address.

macOS stays the default startup disk: restart without the stick (or without
holding Option) to get macOS back.

### 3. Install the sender on the Linux computer

```sh
curl -fL https://github.com/mlainez/retinet/releases/latest/download/retinet-host-x86_64.tar.gz | tar xz
retinet/host/install.sh
```

The installer sets up the sender, the Quick Settings tile and two small
system services, and asks for your password once (on immutable systems
such as Silverblue or Bluefin, run it from the host, not from a toolbox).
The download contains prebuilt binaries for x86-64 (glibc 2.39 or newer,
as on every distribution with GNOME 49).

Then **log out and back in** once, so GNOME loads the tile.

Each release lists the SHA-256 of its downloads and of the binaries in the
package, and GitHub signs a build attestation for the package: `gh
attestation verify retinet-host-x86_64.tar.gz -R mlainez/retinet` checks
that it was built by this repository.

<details>
<summary>Building from source instead</summary>

```sh
git clone https://github.com/mlainez/retinet
retinet/host/install.sh
```

From a source tree the installer builds the sender. That needs Rust 1.89
or newer (`cargo`; use [rustup](https://rustup.rs/) if your
distribution's is older), `clang`, `pkg-config` and the libva and PipeWire
development files:

- Fedora: `sudo dnf install cargo clang pkgconf-pkg-config libva-devel pipewire-devel`
- Debian, Ubuntu: `sudo apt install clang pkg-config libva-dev libpipewire-0.3-dev`, plus Rust from rustup
- Immutable systems (Silverblue, Bluefin, …): install them in a
  [distrobox](https://distrobox.it/); the installer finds it and builds
  there.

</details>

### 4. Use it

Open Quick Settings and click **iMac Display**. Within a few seconds the iMac
shows your desktop. Its menu has:

- **Brightness** of the iMac's panel.
- **Smooth video**: the iMac waits for its panel's refresh before showing a
  new frame. Off, frames appear about 10 ms sooner, but fast motion can show
  a horizontal tear line; on for watching video.
- **Encoder**: *Automatic* or a specific GPU; GPUs that cannot encode are
  listed with the reason.
- **Share iMac USB devices and disks**: lends the iMac's peripherals (see
  below).

Click the tile again to stop. Arrange the iMac relative to your other
monitors in GNOME Settings → Displays, like any monitor.

## From a Mac

The Retinet menu bar app extends a Mac's desktop to the iMac the same way;
a command-line sender does the same from Terminal. Both run on **macOS 15
Sequoia and newer** (15, 26 and 27 today: the versions Apple still
updates), on Apple silicon and Intel Macs, including Intel Macs running
Sequoia through OpenCore Legacy Patcher.

> The macOS sender is new and in testing: until version 0.2.0 is released,
> download it from the
> [0.2.0 beta pre-release](https://github.com/mlainez/retinet/releases/tag/v0.2.0-beta.3)
> (replace `latest/download` with `download/v0.2.0-beta.3` below).

```sh
curl -fL https://github.com/mlainez/retinet/releases/latest/download/retinet-mac-universal.tar.gz | tar xz
mv retinet-mac/Retinet.app /Applications/
xattr -dr com.apple.quarantine /Applications/Retinet.app
open /Applications/Retinet.app
```

The app is signed ad hoc, not notarized by Apple, so macOS refuses to open
it while it carries the quarantine flag that downloads get (Finder reports
it cannot be opened; `open` fails with error -10673). The `xattr` line
removes that flag from Retinet.app alone; Gatekeeper still checks every
other app. If Retinet was opened once before the flag was removed, macOS
keeps it on hold (still error -10673): System Settings → Privacy & Security
→ **Open Anyway** next to *"Retinet" was blocked*, then open Retinet again
and confirm with **Open**. If that last question never shows and the error
stays, the dialog is stuck; `killall CoreServicesUIAgent` (macOS restarts it
at once), then open Retinet again to get the question.

Retinet then sits in the menu bar, with no Dock icon:

- **Start streaming** looks for the iMac and extends the desktop to it. The
  first time, macOS asks to let Retinet record the screen: allow it in
  System Settings → Privacy & Security → Screen & System Audio Recording,
  then start again. The status line shows the frame rate and bitrate while
  streaming. If the iMac restarts, streaming resumes when it is back.
- **iMac brightness** and **Smooth video** (no tearing in fast motion, about
  10 ms more delay) apply at once.
- **Mount iMac disks** (on by default): a few seconds after streaming
  starts, the iMac's disks, SD card and the stick's *Retinet* settings share
  appear in Finder, as network volumes, and they are unmounted when
  streaming stops or the iMac goes away. A volume you eject stays ejected
  until the next time streaming starts. The status line counts them, or
  shows why they could not be mounted.
- **Display size**, **Refresh rate** and **Bitrate** restart the stream with
  the new setting. Sizes are in points; the display is HiDPI, so
  1920 × 1080 is the iMac's full 3840 × 2160 pixels.
- **Start at login**, and **Quit Retinet**, which removes the iMac display.
- The iMac appears as a display named *iMac (Retinet)*; arrange it in
  System Settings → Displays.

From Terminal, `retinet-mac/tdm-send` streams until Ctrl+C (Terminal needs
the screen recording permission then). Its options, with things to try when
testing, are in the [command-line reference](docs/cli.md#tdm-send-on-macos).
The app and the command line share the brightness and smooth video
settings: the files `~/.config/tdm/brightness` (0–100) and
`~/.config/tdm/vsync` (1 or 0), read while streaming. The app keeps its
other settings in `~/.config/tdm/mac.conf`. While `tdm-send` streams, the
iMac's disks are at Finder → Go → Connect to Server → `smb://<imac-ip>`, as
guest.

Not from a Mac yet: the iMac's speakers and microphone, and its USB devices.
Linux receives the iMac's USB devices over USB/IP with a driver in its
kernel; macOS has none, and adding one means a USB driver extension that
only a paid Apple developer account, an entitlement granted by Apple and
notarization can ship. Storage on the iMac's USB ports and SD card still
reaches the Mac, as the disks above. Set `SHARE_USB=no` in the settings so
the iMac keeps its keyboard, trackpad and camera while a Mac streams (on its
own, the iMac lends them to whichever computer streams, and a Mac cannot
use them).

The pointer is drawn into the picture rather than on the iMac's hardware cursor,
and VideoToolbox encodes each frame as one slice, so expect more latency
than from Linux.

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
| Internal disks: every partition it can read | Network drives in the file manager, named after the volume (*Macintosh HD*, …) |
| SD card | *SD Card* network drive (followed by the card's label) |
| The Retinet stick | *Retinet* network drive, to edit the settings |
| Speakers | *iMac speakers* sound output |
| Microphone | *iMac microphone* sound input |

| Filesystem | Shared |
|---|---|
| FAT, exFAT, NTFS, ext2/3/4 | Read-write |
| NTFS of a hibernated Windows (fast startup included) | Read-only: writing would be lost or damage the volume when Windows resumes |
| APFS (macOS 10.13 and later), Fusion Drives included | Read-only: Linux has no reliable APFS write support. A macOS installation shares only its data volume, with your home folder |
| Mac OS Extended (HFS+) | Read-only (Linux cannot write journaled HFS+, the macOS default) |
| FileVault-encrypted APFS, BitLocker | Not shared: Linux cannot unlock them |

`WRITABLE` in the settings changes which filesystems are read-write. Files
written to an ext2/3/4 disk belong to `root` on that disk. EFI and recovery
partitions are never shared.

Everything returns to the iMac when the stream stops, and an SD card
can come and go at any time. The USB stick Retinet booted from never goes
over USB/IP. Only the computer that streams can reach these services. Large
file copies share the gigabit link with the video and slow the picture down
while they run.

## Settings

Settings live in `retinet.conf` on the stick, which lists every setting
with its default. Edit it in the *Retinet* network drive while you stream
with sharing on, or plug the stick into any computer and open its *RETINET*
drive. Changes apply at the next connection (AirPlay ones once no computer
streams); restarting the iMac applies everything.

| Setting | Default | |
|---|---|---|
| `AIRPLAY` | `yes` | `no` turns AirPlay off |
| `AIRPLAY_NAME` | `iMac` | Name in the Screen Mirroring list |
| `AIRPLAY_PASSWORD` | empty | Password AirPlay clients must enter |
| `SHARE_USB`, `SHARE_DISKS`, `SHARE_AUDIO` | `yes` | What the iMac lends |
| `SHARE_INTERNAL` | `yes` | `no` keeps the internal disks private |
| `SHARE_STICK` | `yes` | `no` hides the *Retinet* drive |
| `WRITABLE` | `vfat exfat ntfs ext2 ext3 ext4` | Filesystems shared read-write; `hfsplus` may be added (non-journaled volumes only) |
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

## Known issues

- **Stretched, washed-out picture after switching the iMac on from off.**
  Depending on how the firmware starts, the panel can come up in its
  two-link 5K mode, of which Retinet drives only the left half, stretched
  across the screen. Restart the iMac (from macOS, or with the power button
  and then on again) holding **⌥ Option** and pick **Retinet**: started this
  way it comes up in its 3840×2160 mode. Retinet will handle this itself in
  a later version.

## Limits

- **3840×2160, not 5120×2880**: Retinet drives the panel's single-link
  mode. Native 5K needs the panel's second DisplayPort link brought up; see
  the amd-gfx series *"drm/amd: Enable 2x1 tiled display support on Apple
  Intel Retina iMacs"*.
- One Linux computer at a time.
- Anyone on the network can stream to the iMac or mirror to it; set an
  AirPlay password on shared networks.
- No CPU encoder yet: the sender needs a GPU with a VA-API H.264 encoder.

## Documentation

- [Command-line reference](docs/cli.md): every option of the senders and
  the other programs, and what to try when testing.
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
