# Changelog

## Unreleased

- Full 5120×2880: the iMac kernel drives both halves of the Retina 5K
  panel (Richard Lane's amd-gfx series, plus the same framebuffer fix for
  the iMac15,1's GPU). Senders stream either 3840×2160, scaled up by the
  iMac as before, or the panel's own 5120×2880, sent as two halves: the
  tile's *Full resolution* switch, `tdm-send --native`, and the Mac app's
  *Resolution* menu.
- The panel no longer comes up stretched after a cold start.
- The screen goes off after 10 minutes with nothing to show, and comes
  back for a computer, AirPlay or a key press (`SCREEN_SLEEP`).
- Pictures behind the screen's text, as on an Apple TV: ten public-domain
  photographs (NASA, US National Parks) or your own, from the stick's
  `backgrounds` folder, drifting slowly and crossfading every 30 seconds
  (`BACKGROUND_SECONDS`), drawn by the GPU.
- The iMac is an AirPlay speaker too: music from an iPhone, iPad or Mac
  plays on its speakers, with the cover art, title and artist on screen.
- macOS: the Mac's sound moves to the iMac's speakers while it streams
  (a Core Audio tap mutes it on the Mac); the Mac's volume keys set its
  level.
- macOS: the pointer moves on the iMac's hardware cursor, at full rate,
  instead of in the picture.
- macOS: the iMac display is a Retina display with "looks like" sizes, as
  with a cable; the size chosen in System Settings is kept.
- The iMac's beacon carries its panel size (`TDM-HERE <ip> <w>x<h>`);
  senders before 0.3 no longer find it.
- A Thunderbolt cable between the iMac and a computer is a network link:
  the iMac gives the computer an address on it, announces itself there,
  and senders prefer it to the LAN. Tested through Apple's Thunderbolt 3
  to Thunderbolt 2 adapter with an Intel MacBook Pro, and with a
  Framework 13 on Linux through a CalDigit TS4 dock (the adapter got no
  link on the laptop's own ports).
- macOS: faster on Intel Macs (low-latency rate control only on Apple
  silicon) and in 5K (each half captured and encoded on its own); `tdm-send
  --bench` measures the encoder.

## 0.2.0 — 2026-12-01

The iMac image is unchanged from 0.1.0.

- A sender for macOS 15 and newer, Apple silicon and Intel (one universal
  binary, `retinet-mac-universal.tar.gz`): virtual display, ScreenCaptureKit
  capture, VideoToolbox H.264 in its low-latency mode. A menu bar app,
  Retinet.app: start and stop, brightness, smooth video, display size,
  refresh rate, bitrate, start at login; streaming resumes when the iMac
  comes back; the iMac's disks are mounted while streaming. And `tdm-send`
  for the command line.
- `--brightness`, `--vsync` and `--no-vsync` on both senders' command lines.
- A guide to using Retinet from a Mac, `docs/macos.md`.
- Releases carry SHA-256 checksums of every download and binary, and build
  provenance attestations for the sender packages.

## 0.1.0 — 2026-12-01

First release.

- The iMac image: a RAM-only Buildroot system booted from a USB stick on the
  27-inch Retina 5K iMac (tested on the late 2014 model).
- Extended GNOME desktop at 3840×2160, 60 Hz, 16–18 ms end to end: Mutter
  virtual monitor, zero-copy VA-API H.264 encoding, sliced CPU decoding and
  immediate page flips on the iMac, hardware cursor.
- *iMac Display* Quick Settings tile: discovery, GPU choice, brightness,
  smooth video (flips on the panel's refresh: no tearing, about 10 ms
  more), peripheral sharing.
- The iMac's peripherals on the Linux computer: USB devices over USB/IP;
  every readable partition of its disks and SD cards over SMB (FAT, exFAT,
  NTFS and ext4 read-write; APFS, Fusion Drives included, and HFS+
  read-only); speakers and microphone as PipeWire devices.
- AirPlay screen mirroring with sound from iPhones, iPads and Macs, while
  no Linux computer streams.
- The power button shuts the iMac down.
- Settings in `retinet.conf` on the stick, which is also a network share.
- The stick shows as "Retinet" in the Mac's Startup Manager.

Known issue: after a cold start the panel can come up in its two-link 5K
mode and the picture is stretched; restart holding ⌥ Option (see the
README).
