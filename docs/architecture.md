# How Retinet works

## Why over the network

The Retina 5K iMacs have no video input at all: their Thunderbolt 2 ports
only output video, their USB controllers can only be hosts (so the iMac
cannot pose as a USB display), and an HDMI capture card on USB 3 tops out
far below the panel's resolution. Gigabit Ethernet carries a compressed 4K
desktop at 60 fps comfortably, so the iMac becomes a network display: a
small Linux system decodes a stream from the other computer and shows it on
the panel.

## Components

```
 Linux computer (GNOME, Wayland)                     iMac (Retinet image, runs from RAM)
 ┌──────────────────────────────────────┐            ┌───────────────────────────────────────┐
 │ Quick Settings tile (GNOME extension)│            │ tdm         supervisor: slate, beacon, │
 │   starts/stops ↓, mounts SMB shares  │            │             hands the screen over      │
 │ tdm-send (user service)              │  Ethernet  │ tdm-rx      RTP → libavcodec → KMS     │
 │   Mutter virtual monitor → PipeWire  │ ─────────▶ │             hardware cursor            │
 │   → VA-API H.264 → RTP               │            │ tdm-share   USB/IP, SMB, audio, while  │
 │   cursor, audio devices, discovery   │ ◀───────── │             a sender streams           │
 │ tdm-helper (root, system services)   │            │ tdm-airplay UxPlay, while none does    │
 │   USB/IP client, GPU clock boost     │            │                                        │
 └──────────────────────────────────────┘            └───────────────────────────────────────┘
```

| Component | Language | Source |
|---|---|---|
| `tdm-send`: sender for Linux | Rust | `rust/tdm-send/` |
| `tdm-send` for macOS 15+: virtual display (CGVirtualDisplay), ScreenCaptureKit, VideoToolbox | Rust | `rust/tdm-send-mac/` |
| The wire protocol both senders share | Rust | `rust/tdm-proto/` |
| `tdm-helper`: USB/IP and GPU clocks, as root | Rust | `rust/tdm-helper/` |
| iMac Display tile | GJS | `host/gnome-extension/` |
| `tdm`: the iMac's supervisor | Rust | `rust/tdm/` |
| `tdm-rx`: receiver | Rust | `rust/tdm-rx/` |
| `tdm-share`, `tdm-airplay` | POSIX sh | `br2-external/board/imac5k/rootfs-overlay/usr/bin/` |
| The image: kernel, initramfs, packages | Buildroot | `br2-external/` |

The image is one EFI file (`EFI/BOOT/BOOTX64.EFI`): the kernel with its
initramfs and command line built in, which the Mac firmware starts directly.
The whole system lives in RAM; nothing is written to the iMac's disks.

## The video path

1. **Capture.** `tdm-send` asks Mutter (GNOME's compositor) over D-Bus for a
   virtual monitor (`RemoteDesktop` + `ScreenCast.RecordVirtual`), so GNOME
   lays windows out on it like on any monitor. Frames arrive through
   PipeWire as DMA-BUFs in GPU memory; the pointer arrives separately as
   metadata.
2. **Encode.** The DMA-BUF is imported into VA-API without a copy, converted
   to NV12 (BT.709, limited range) by the GPU's video processor and encoded
   as H.264 by its encoder: constant quality, no B-frames, 8 slices per
   frame, CAVLC. The sender writes the SPS, PPS and slice headers itself,
   since some drivers write none.
3. **Network.** RTP over UDP (RFC 6184), timestamped with the capture time.
4. **Decode.** `tdm-rx` decodes with libavcodec, one thread per slice, in
   low-delay mode. The iMac's own video decoder is not used: its CPU decodes
   a slice-threaded 4K frame in about 5 ms.
5. **Display.** The newest picture is uploaded as three textures, converted
   to RGB by a shader and scaled to the panel by the GPU, then shown with an
   immediate (asynchronous) page flip: no waiting for vblank. Fast motion can
   then show a tear line; the tile's *Smooth video* switch (heartbeat
   `v=1`) makes flips wait for the refresh instead, as AirPlay always does.
6. **Cursor.** Pointer position and shape travel in their own small packets
   to the iMac's hardware cursor plane, so the pointer moves at full rate
   even when the picture does not change.

### Latency

Measured from GNOME handing a frame over to the page flip on the iMac (the
two clocks are matched over UDP), with a video playing: **16–18 ms**.
About 6.5 ms of it is encoding, 5 ms decoding and 4.5 ms from decoded to on
screen. `tdm-rx` logs this breakdown every 5 s to `/tmp/tdm-rx.log`.

What made the difference:

- **GPU clock boost.** Left to power management, the encoder sleeps between
  frames and a 4K frame takes 16–28 ms instead of about 7 ms (RX 7800 XT).
  While it streams, `tdm-gpu-boost@<render node>` holds the encoding GPU's
  video clocks at their top level (amdgpu) or its minimum GT frequency at
  RP0 (Intel).
- **CAVLC instead of CABAC.** The stream is larger, but the iMac decodes a
  200 KB frame in 5 ms instead of 9 ms.
- **Immediate flips.** 4.5 ms instead of 13–18 ms from decoded to on screen.

## Protocol and ports

All UDP unless noted. `PORT` is 5000 by default (`tdm-send --port`).

| Port | Direction | Content |
|---|---|---|
| 4996 | iMac → broadcast | Beacon `TDM-HERE <ip> <w>x<h>[ tb]` (the panel's pixels), every second, idle or streaming, on each of the iMac's links with its address there; `tb` marks a Thunderbolt link. Senders find the iMac with it, learn whether it can show 5K, prefer a Thunderbolt link to the LAN, and notice when it is gone. |
| PORT | sender → iMac | RTP H.264, payload type 96; for a frame wider than 4096, its left half |
| PORT+1 | sender → iMac | The right half of a frame wider than 4096, with the same RTP timestamps |
| PORT−1 (4999) | sender → iMac | Heartbeat `TDM1 <w>x<h>@<fps> h264 <parts>[ b=<percent>][ v=1]`, 4 per second. `<parts>`: 1, or 2 for halves side by side. `b=` sets the backlight, `v=1` flips on the panel's refresh (a change restarts the receiver). |
| PORT−2 (4998) | iMac → sender | `TDM-KEY`: keyframe request after packet loss |
| PORT−3 (4997) | sender → iMac | Cursor packets `TDMC`: position, visibility, shape (ARGB, at most 64×64) |
| PORT−5 (4995) | iMac → sender → iMac | Clock probes, for the latency measurement |
| 5010 | sender → iMac | Speakers: RTP L16, 48 kHz stereo, 5 ms packets |
| 5011 | iMac → sender | Microphone: RTP L16, 48 kHz stereo |
| TCP 3240 | sender → iMac | USB/IP |
| TCP 445 | sender → iMac | SMB (ksmbd): guest shares of the iMac's disks, SD cards and the stick |

While a sender streams, an nftables rule on the iMac drops connections to
3240 and 445 from any other address. 1.5 s without heartbeats ends the
session: the iMac stops the receiver, takes its peripherals back and shows
the slate again.

## The iMac side

`tdm` owns the display. Idle, it draws the slate's text (tiled panels are
composed into one image) on a transparent layer, and `tdm-rx --idle` lays it
over the backgrounds on the GPU, drifting and crossfading them; if that
fails, `tdm` draws the slate itself. Idle, it also runs `tdm-airplay`. When
heartbeats arrive it stops the idle screen and
AirPlay, drops DRM master, starts `tdm-rx` and runs `tdm-share start`.

**AirPlay.** UxPlay receives the mirrored stream and decrypts it, but does
not display it: it forwards the H.264 as RTP to 127.0.0.1:5200, where a
second `tdm-rx` shows it with the same GPU path (letterboxed, with the
stream's own colour range and matrix). A one-line patch makes UxPlay create
a state file while a client mirrors; `tdm` then hands the display over.
`tdm` binds the 5200 socket itself before mirroring begins and passes it to
`tdm-rx`, so the first keyframe waits in the socket buffer while `tdm-rx`
starts. UxPlay plays the sound on the speakers directly.

**Sharing** (`tdm-share`):

- USB devices are exported with USB/IP. `tdm-helper` on the sender attaches
  them through the kernel's `vhci-hcd` and detaches them cleanly when the
  stream stops (setting `authorized=0` first, so drivers let go).
- Every partition of the internal disks and of an SD card that Linux can
  read is mounted on the iMac and served with the kernel's SMB server as a
  guest share named after its volume label. FAT, exFAT, NTFS and ext2/3/4
  are mounted read-write (`WRITABLE`); APFS (through the linux-apfs-rw
  module, both halves of a Fusion Drive together) and HFS+ read-only. A
  read-write mount the kernel refuses (a dirty NTFS, a journaled HFS+)
  falls back to read-only, and an NTFS whose `hiberfil.sys` says Windows is
  hibernated is never mounted read-write. An APFS container with a macOS
  installation shares only its data volume (the one whose `Users` folder
  holds homes). EFI, Apple boot and Windows recovery partitions are
  skipped. SD cards are watched and come and go.
- The tile lists the shares (GVfs browses the server once its location is
  mounted anonymously) and mounts each one, so the sender needs nothing
  beyond GNOME's SMB support.
- Speakers and microphone are RTP L16 streams. On the sender they are
  PipeWire nodes created by `tdm-send` (*iMac speakers*, *iMac
  microphone*), so applications pick them like any sound device.

**Power button.** `tdm` watches the ACPI power-button input devices; a press
stops the receivers, releases the peripherals and calls `poweroff`.

**Settings.** At boot, `S39retinet-conf` mounts the stick's FAT partition
read-write on `/run/retinet-stick` (with `flush`, as the stick may be pulled
at any time). `tdm-share` and `tdm-airplay` read `retinet.conf` there each
time they start, and `tdm-share` serves the partition as the *Retinet*
share.

## The sender side

The tile drives systemd: `tdm-send.service` (user) streams; while it streams
to an iMac, the tile starts `tdm-gpu-boost@<render node>.service` and, with
sharing on, `tdm-devices@<ip>.service` (both system services running
`tdm-helper`). A polkit rule lets local administrators start and stop
exactly those units without a password. `tdm-send` reports its state in
`$XDG_RUNTIME_DIR/tdm/status.json`, which the tile polls.

GPU choice (*Automatic*): the GPU driving the screens if it can encode H.264
through VA-API, else the first one that can. `tdm-send --list-gpus` prints
what the tile shows.

## Security model

Retinet is designed for a home network or a direct cable.

A Thunderbolt cable between the iMac and a computer is a network link of
its own (`thunderbolt0`, Linux's Thunderbolt networking): the iMac takes
172.27.86.1 and serves DHCP on that cable alone (172.27.87.x on its second
port), with no router, so the computer's other traffic stays on its own
network. Not yet tested with a Mac's Thunderbolt Bridge.

- Video, heartbeats and AirPlay are unauthenticated: anyone on the network
  can display something on the iMac. `AIRPLAY_PASSWORD` protects AirPlay.
- Only the streaming sender can reach USB/IP and SMB. The shares are
  guest shares: that sender can write to every read-write filesystem, the
  stick included. APFS and HFS+ volumes are mounted read-only on the iMac,
  whatever the client asks.
- On the sender, the polkit rule allows the tile's two system services and
  nothing else.
- The debug image accepts SSH as root without a password; use the release
  image unless you develop Retinet.
