# target_mode

Target Display Mode for a 2014/2015 27-inch Retina 5K iMac: the iMac boots a
RAM-only Buildroot image from a USB stick and shows a GNOME virtual monitor
streamed from a Linux machine over Ethernet at 5120×2880. Design and phases:
[PLAN.md](PLAN.md).

## Layout

| Path | What |
|---|---|
| `br2-external/` | Buildroot external tree (defconfig, kernel fragment, overlay, image scripts) |
| `sender/tdm-send.py` | Sender: GNOME virtual monitor → 4 × HEVC quadrants → RTP/UDP |
| `receiver/proto/rx-gst.sh` | Prototype receiver (GStreamer) used until the C receiver exists |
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

The iMac takes a DHCP lease if one is offered within ~3 s. Otherwise it uses
`10.42.0.1` and hands out `10.42.0.10–20` on the cable. On the sender, use a
NetworkManager profile with IPv4 "Automatic (DHCP)" on the port that faces the
iMac.

The debug image has a root shell on the screen (a USB keyboard is needed: no
Bluetooth) and over SSH: `ssh root@10.42.0.1` (no password).

## Phase 0 on the iMac (debug image)

```sh
# on the sender
tools/make-bench-clips.sh bench-clips 10
scp -r bench-clips root@10.42.0.1:/tmp/
ssh root@10.42.0.1 'imac-probe > /tmp/probe.txt; decode-bench /tmp/bench-clips'
scp root@10.42.0.1:/tmp/probe.txt .
```

`decode-bench.sh` prints the frame rate per codec for the full frame and for
the four quadrants decoded in parallel. 60 or more in the quadrant column means
5K60 is reachable.

## Stream (prototype)

```sh
# iMac (debug image): shows one panel tile until the C receiver lands
rx-gst
# sender
sender/tdm-send.py --to 10.42.0.1            # GNOME asks once to share a virtual screen
sender/tdm-send.py --to 10.42.0.1 --test     # test pattern, no portal
```

Sender dependencies, Ubuntu 24.04 (the dev container, tested):
`python3-gi gir1.2-gstreamer-1.0 gstreamer1.0-plugins-{base,good,bad}
gstreamer1.0-pipewire mesa-va-drivers`. On Fedora: `python3-gobject
gstreamer1-plugins-{base,good,bad-free} pipewire-gstreamer`, plus
`mesa-va-drivers-freeworld` from RPM Fusion, because Fedora's Mesa ships
without HEVC encoding.
