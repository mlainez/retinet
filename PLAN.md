# Target Display Mode for a 2014/2015 27" Retina 5K iMac

Goal: the iMac boots a RAM-only Linux from a USB stick and becomes a **full
5120×2880 extra monitor for one Linux machine** (the sender: Ryzen 7 7800X3D,
Radeon RX 7800 XT, GNOME on Wayland). A restart brings the iMac back into
macOS.

## 1. Decisions and why

| Question | Answer |
|---|---|
| Can the iMac take video in on a cable? | No. Its Thunderbolt 2/Mini DisplayPort ports only output video. |
| Can it act as a USB display device (the USB "display gadget" idea)? | No. The iMac's USB controllers can only act as a host. There's no device-mode controller, so Linux's USB-display gadget support has nothing to run on. TB2 can't act as a USB device either. |
| HDMI capture card? | Works with no software on the sender, but tops out at 2560×1440 on these iMacs (USB 3 Gen1). Kept as a fallback (§9). |
| **Transport** | **A direct Ethernet cable**, sender `eno1` ↔ iMac Gigabit Ethernet. A 5K desktop stream needs 50–250 Mb/s. |
| **Virtual monitor on the sender** | GNOME's own virtual monitor, requested through the screen-cast API (xdg-desktop-portal ScreenCast with source type *virtual*). GNOME then treats it as a real 5120×2880 monitor. No kernel module and no fake EDID. |
| Encode | RX 7800 XT hardware HEVC encoder (VA-API), low-latency settings. Nearly free for the sender. |
| **Decode on the iMac** | The 2014/15 GPU decoder (UVD 3 on the M290X/M390 Pitcairn, UVD 6 on the M295X/M395X Tonga) cannot decode a 5K frame. The frame is therefore sent as **four 2560×1440 quadrant streams**, each decoded on its own CPU core (and on UVD if Phase 0 shows that it is faster). |
| opendisplay.app? | Close in spirit, but its Linux sender is beta, encodes on the CPU with x264, H.264 tops out at 4096×2304, and its receiver needs a GTK4 desktop. Good for a quick sanity test (§8). Not the final design. |
| OS image | **Buildroot, kernel + initramfs packed as one UKI EFI file** on a FAT32 stick. Alpine diskless is used only for prototyping. |

## Status

| Item | State |
|---|---|
| Buildroot external tree, debug/release defconfigs, EFI-stub image | Written, config verified (all options resolve) |
| Sender `tdm-send` (portal virtual monitor, dmabuf, 4 × VA-API HEVC, RTP) | Works with `--test` on the RX 7800 XT: 5K60 encode, 4 streams at 60 fps over loopback. GPU-side quadrant crop verified. Real portal session not yet tried. |
| Prototype receiver `rx-gst` | Reassembles the 4 quadrants into 5120×2880 at 60 fps (loopback, on the sender's CPU) |
| Phase 0 tools (`imac-probe`, `make-bench-clips`, `decode-bench`) | Working, included in the debug image |
| Kernel | 7.3.6 (stable), pinned with its kernel.org hash. Toolchain headers 6.19 |
| `tdm` supervisor (C) | "No signal" slate with IP and instruction, tile-aware across connectors. Heartbeat on UDP 4999 → starts the receiver. 1.5 s without it → back to the slate. Full cycle verified in QEMU through UEFI |
| Peripheral sharing (`tdm-share` on the iMac, `tdm-devices` + audio in `tdm-send`) | USB/IP for all USB devices (camera, mic, Bluetooth controller, ports), NBD for the SD card and removable disks (rw) and the internal disks (read-only, server-enforced; `DISKS_RW` opts a partition into rw), auto-mount on the sender, RTP audio for speakers/HDA mic, firewall limited to the sender. Verified in QEMU: USB devices listed from the sender, SD file and internal disk read back byte-identical over NBD, writes to the internal disk refused, `DISKS_RW` partition exported rw, both audio directions flowing, everything released when the sender stops. Untested: USB/IP attach and NBD mount on the sender (the dev container cannot load `vhci-hcd`/`nbd`) |
| iMac measurements | **Pending**: need the debug image booted on the iMac |
| C video path inside `tdm` (decode + both tiles) | Not started. Its design depends on the Phase 0 results. Until then the feed goes through `rx-gst` and covers one tile |

No-signal behaviour: the iMac stays on the slate until a sender appears. The
"reboot after 60 s without sender" idea from §3.3 is dropped. Restarting
(power button) returns to macOS.

## 2. Known facts about the panel under Linux (2014/2015)

From reports on the Linux Mint forum (a late-2015 27" 5K iMac with the Pitcairn
GPU):
- Full **5120×2880@60** works under `amdgpu`. The default `radeon` driver fails.
- The working command line forced the GPU onto amdgpu:
  `radeon.si_support=0 radeon.cik_support=0 amdgpu.dc=1 amdgpu.mst=1 video=eDP-1:5120x2880@60`
  (and, for us, `amdgpu.si_support=1 amdgpu.cik_support=1` explicitly).
- amdgpu shows the panel as **two tiles of 2560×2880** (two DisplayPort
  streams). Desktops needed a hand-made xrandr mode. Under X11, choosing 5K at
  first gave a black screen with stray cursors.
- **Consequence:** the receiver does not rely on any desktop to set up the
  panel. `tdm` lights both tiles itself with one atomic KMS commit (left tile =
  source x 0–2559, right tile = x 2560–5119). This is the highest-risk item and
  the first thing Phase 0 proves.

## 3. Architecture

```
SENDER (Fedora, GNOME Wayland)                              iMac (USB stick, RAM only)
┌──────────────────────────────────────┐                   ┌──────────────────────────────────┐
│ tdm-send                             │                   │ tdm (single C program, KMS)      │
│  portal ScreenCast(VIRTUAL)          │   UDP/RTP         │  4 × decoder threads             │
│   → GNOME virtual monitor 5120×2880  │   4 streams       │   (libavcodec SW or VA-API)      │
│  PipeWire dmabuf frames              │ ════════════════▶ │  → NV12 quadrants → GL/plane     │
│  → VA-API crop+encode ×4 (HEVC,      │  direct Ethernet  │  → 2 tiled CRTCs, 1 atomic flip  │
│    no B-frames, intra refresh)       │  ◀── control ──── │  idle screen, stats, power key   │
│  input/hotplug: start/stop on reply  │   (TCP: hello,    │                                  │
└──────────────────────────────────────┘   keyframe req)   └──────────────────────────────────┘
```

### 3.1 Sender: `tdm-send` (runs on this host as the user)
- Written in Python with GStreamer (fastest to iterate). Rewrite in C/Rust only
  if Python gets in the way of latency.
- Discovery: the iMac announces `_tdm._tcp` over mDNS, or the sender uses a
  fixed IP on the point-to-point link.
- Session:
  1. TCP control connection: the iMac says hello (panel 5120×2880, decoder
     capabilities). The sender replies with the stream config.
  2. Call `org.freedesktop.portal.ScreenCast` with `SourceType=VIRTUAL` and
     cursor mode *embedded*. GNOME creates a virtual monitor of the size the
     PipeWire stream requests. The one-time permission prompt can be remembered
     with a portal restore token.
  3. Run a GStreamer pipeline:
     `pipewiresrc (dmabuf) → tee → 4× vapostproc crop 2560×1440 → vah265lpenc (CBR, no B-frames, GOP ∞ + intra-refresh) → rtph265pay → udpsink`.
     Each quadrant is its own RTP stream on its own port, timestamped from the
     same capture clock.
  4. When the iMac disconnects or the session stops, the virtual monitor
     disappears and GNOME moves windows back.
- Scale: GNOME 200% on the virtual monitor (looks like 2560×1440, Retina
  sharp).
- A desktop entry or keyboard shortcut "Use iMac as display" starts and stops
  it, plus a systemd user unit.

### 3.2 Link
- LAN or direct Cat6 cable. The iMac is only ever a DHCP client (retrying in
  the background, never blocking boot); it never serves DHCP, so it is safe
  on any network. On a direct cable the sender's NetworkManager "Shared to
  other computers" mode serves the address; without any DHCP the iMac falls
  back to a MAC-derived `169.254.x.y` link-local address.
- Budget: 4 × 15–60 Mb/s at 60 fps. The sender can raise the bitrate briefly
  during full-screen motion.
- UDP loss is handled by a keyframe/intra-refresh request on the control
  channel. A direct cable makes loss rare.
- No encryption on a point-to-point cable. Add a pre-shared key only if the
  link ever goes through a switch.

### 3.3 Receiver: `tdm` (on the iMac stick)
1. **Panel:** open amdgpu, find both tile connectors (the `TILE` property),
   modeset both CRTCs at 2560×2880@60 in one atomic commit, then show the
   idle screen ("Waiting for sender", IP address).
2. **Network:** DHCP client on `eth0` with link-local fallback, mDNS announce
   (a minimal responder built into `tdm`, or avahi), TCP control server.
3. **Decode:** four threads, one per quadrant, each running libavcodec HEVC
   with `flags=low_delay` and one thread per decoder. If Phase 0 shows that UVD
   decodes 2560×1440 faster, use VA-API instead (radeonsi VA).
4. **Present:** upload each decoded NV12 quadrant as a texture (or import it
   as a dmabuf on the VA path). Draw the left half (TL+BL) on tile 0 and the
   right half (TR+BR) on tile 1. Flip both CRTCs together. Present only when
   all four quadrants of a frame have arrived, otherwise reuse the last
   complete frame, so the quadrants never tear apart.
5. **Exit:** short press of the power button → `reboot`, back to macOS since
   it stays the default startup disk. Sender gone for 60 s → `reboot`
   (configurable). Holding the power button off is harmless (RAM only).

## 4. Fallbacks if the iMac CPU can't decode 5K60

Measured in Phase 0, applied in this order:
1. HEVC → H.264 (roughly half the decode cost), or AV1 if the iMac CPU shows a
   better result with `dav1d`.
2. 5K at 30 fps for desktop work (text stays Retina sharp, motion halves).
3. Damage-only updates: the sender sends a quadrant only when it changed, so a
   static desktop costs nothing to decode.
4. 2560×1440 at 60 fps, upscaled exactly 2× on the iMac (the old TDM look).

## 5. Buildroot image (iMac)

- **Kernel:** current longterm release, minimal. `EFI_STUB`, `DRM_AMDGPU`,
  `DRM_AMDGPU_SI`, `DRM_AMDGPU_CIK`, `DRM_AMD_DC`, `DRM_RADEON` off, `TIGON3`
  (the iMac's Broadcom Gigabit Ethernet, Phase 0 confirms), `USB_XHCI_HCD`,
  `USB_HID`, `HID_APPLE`, `SENSORS_APPLESMC`, ACPI button, backlight. No Wi-Fi,
  audio or disk filesystems. zstd initramfs built in.
- **Cmdline (built into the UKI):** `quiet loglevel=3 amdgpu.si_support=1 amdgpu.cik_support=1 radeon.si_support=0 radeon.cik_support=0 amdgpu.dc=1 vt.global_cursor_default=0`.
- **Firmware:** only the Pitcairn/Tonga amdgpu blobs (`amdgpu/pitcairn_*` or
  `amdgpu/tonga_*`) and the tg3 firmware if needed.
- **Userspace:** BusyBox (init, udhcpc, acpid), eudev, libdrm, Mesa radeonsi
  (GLES for the tile compositing). Plus FFmpeg (libavcodec HEVC/H.264 only,
  other codecs off) and `tdm`. Target UKI size under 60 MB.
- **`br2-external/` layout:** `configs/tdm_imac5k{,_debug}_defconfig` and
  `board/imac5k/` (kernel fragment, firmware list, `post-image.sh` → UKI +
  `genimage` → `tdm-imac.img`). Plus `package/tdm/`. Pinned to a Buildroot LTS
  release.
- **Entering target mode:** hold ⌥ at power-on and choose **EFI Boot**.

## 6. Repository layout (this directory)

```
target_mode/
├── PLAN.md
├── receiver/        tdm (C): kms.c tiles.c net.c decode.c present.c main.c
├── sender/          tdm-send (Python + GStreamer), .desktop, systemd user unit
├── br2-external/    Buildroot external tree (§5)
└── tools/           bench scripts used in Phase 0
```

## 7. Phases

| # | Phase | Work | Exit criteria |
|---|---|---|---|
| 0 | **Discovery (½–1 day)** | Fedora live USB on the iMac with the kernel parameters from §2. Record `lspci -nn` (Pitcairn vs Tonga), `drm_info` (tiles, plane formats), `vainfo`. **Decode benchmark:** `ffmpeg -benchmark` on 5K and on 4×1440p HEVC/H.264/AV1 desktop recordings made on the sender. Check the NIC driver. | The panel lights both tiles at 60 Hz under KMS (`modetest` with two CRTCs). The decode strategy is chosen from the numbers. |
| 1 | **Prototype (1–2 days)** | Sender: portal virtual monitor + GStreamer encode → UDP. Receiver on the live USB: `gst-launch` decode → `kmssink`, one quadrant at a time, then four. Optional opendisplay test (§8). | A GNOME virtual monitor visible on the iMac. Latency measured by filming a stopwatch. |
| 2 | **Buildroot UKI (2 days)** | br2-external, kernel fragment, firmware, UKI, stick image, DHCP client, debug variant | Option-menu → idle screen in < 3 s. Ping from the sender. |
| 3 | **`tdm` receiver (4–5 days)** | Tiled modeset, control protocol, 4-way decode, frame assembly, GL tile composition, idle screen, power key, timeout → reboot | 5K desktop at the target fps, no tearing at the tile or quadrant seams |
| 4 | **`tdm-send` (2–3 days)** | Portal session with restore token, crop+encode ×4, rate control, keyframe requests, start/stop UI | One click on the sender → iMac becomes a monitor. Stopping → GNOME moves windows back |
| 5 | **Polish (1 day)** | Brightness keys, fan sanity, README | Usable every day |

**Targets:** 5120×2880 at 60 fps (at least 30 fps for desktop work) and
≤ 50 ms glass-to-glass.

## 8. Quick sanity test with opendisplay (optional, Phase 1)

Run the opendisplay Linux receiver on the iMac's Fedora live session and
`od-sender run --to <imac>` on this host. It proves the network path and the
GNOME virtual output in about 30 minutes. It will be capped at 4096×2304
H.264 with CPU encoding, and GNOME support is listed as experimental. It is a
fallback if the custom pipeline stalls. Its protocol (TCP, JSON control +
Annex-B video) is simple enough that `tdm` could also speak it later.

## 9. Fallback with no sender software: HDMI capture

A USB 3 HDMI capture card that outputs 2560×1440@60 uncompressed, upscaled
exactly 2× by `tdm`. It works for any HDMI source, but it is not full 5K.

## 10. Risks

| Risk | Mitigation |
|---|---|
| Both tiles don't light reliably under KMS | Phase 0 gate. Try `amdgpu.mst=1`, the `video=` mode string and an explicit two-CRTC atomic commit. Last resort: 2560×2880 on one tile plus a mirrored layout |
| iMac CPU too slow for 5K60 decode | §4 ladder. Measured in Phase 0 before any code is written |
| GNOME virtual monitor quirks (refresh rate, size negotiation) | Phase 1 validates. Alternative: force an unused connector on the RX 7800 XT on with a 5K EDID override (`drm.edid_firmware`) and capture that output |
| Visible seams between quadrants | Frame assembly with a shared timestamp. Encoder CBR with the same QP limits on all four streams |
| Portal asks for permission on every start | Restore token stored by `tdm-send` |
