# Command-line reference

Every program Retinet runs, with its options. The GNOME tile and the iMac
start them for you; this is for testing, tuning and troubleshooting.

## tdm-send on macOS

```sh
retinet-mac/tdm-send [options]
```

| Option | Default | What it does |
|---|---|---|
| `--to IP\|auto` | `auto` | The iMac to stream to. `auto` waits for the first iMac that announces itself on the network (UDP 4996). |
| `--port N` | `5000` | First UDP port. The sender also uses N−1 (heartbeat), N−2 (keyframe requests) and N−5 (clock probes). Must match the iMac (5000). |
| `--native` | off | Stream at the iMac panel's own resolution, 5120×2880 on the Retina 5K iMac, as two halves (two encoders, PORT and PORT+1). Without it, or when the iMac does not report its panel, the stream is 3840×2160. |
| `--points WxH` | System Settings' choice | The size the iMac display **looks like**, as macOS lays out windows. The display is HiDPI: macOS renders twice that and the capture scales it to the stream, as for a display with a cable. Offered: 1280×720 up to 2560×1440 (4K) or 3200×1800 (5K). Without it, the size last chosen in System Settings → Displays is kept, else half the stream (1920×1080 or 2560×1440). |
| `--fps N` | `60` | Refresh rate of the iMac display and the most frames per second sent. |
| `--bitrate N` | `50` | Target bitrate in megabits per second. Higher is sharper in busy pictures; it does not change the frame rate. |
| `--stats` | off | Prints, every 5 s: frames captured and dropped (a newer frame came while the encoder was busy), frames encoded and sent, the bitrate, and per frame the 5K crop time, the time handing the frame to VideoToolbox and the time from capture to encoded. |
| `--no-audio` | off | Keeps the Mac's sound on the Mac. By default it moves to the iMac's speakers (RTP L16 to PORT+10, as from Linux), muted on the Mac by a Core Audio tap; without the System Audio Recording permission it plays on both. |
| `--bench` | off | Measures this Mac's H.264 encoder (4K and 5K halves, with and without low-latency rate control and real-time mode) and the 5K crop for a few seconds each, prints frames per second and times, and exits. Needs no iMac. |
| `--brightness N` | the file, else the iMac's | The iMac's backlight, 0–100 %. |
| `--vsync` | the file, else off | Frames wait for the iMac's refresh: no tearing in fast motion, about 10 ms more delay. |
| `--no-vsync` | | Frames are shown at once: lowest delay, fast motion can tear. |
| `-h`, `--help` | | Lists the options. |

At start it prints the display mode in use and whether VideoToolbox encodes
on the **hardware** encoder or in **software** (on the CPU):

```
tdm-send: the iMac display looks like 1920x1080, rendered at 3840x2160, 60 Hz; streamed at 3840x2160
tdm-send: H.264 3840x2160 at 50 Mb/s on the hardware encoder
tdm-send: 59.8 fps captured, 59.8 encoded and sent (6.1 ms per frame), 47.9 Mb/s
```

Reading `--stats`:

- **Captured** is what macOS delivers. It only sends a frame when the screen
  changes, so a still desktop or a 30 fps video gives fewer; drag a window
  to measure the maximum.
- **Encoded** below **captured** means the encoder cannot keep up; the
  encoding time then approaches or exceeds the frame time (16.7 ms at
  60 fps).

Ctrl+C stops it and removes the iMac display. Exit status: 0 stopped, 1
error, 2 bad option, 3 the iMac went away.

### Things to try

| To find out | Run |
|---|---|
| The baseline | `tdm-send --stats` |
| The panel's full resolution | `tdm-send --stats --native` |
| More space on the iMac (5K) | `tdm-send --stats --native --points 3200x1800` |
| Larger text | `tdm-send --stats --points 1280x720` |
| Whether 60 fps is needed | `tdm-send --stats --fps 30` |
| Sharpness against bandwidth | `tdm-send --stats --bitrate 20`, then `--bitrate 100` |
| Tearing against delay | `tdm-send --stats --vsync`, then `--no-vsync` |
| A specific iMac, skipping discovery | `tdm-send --to 192.168.1.42` |

The stream always has the panel's pixels (or 4K): `--points` changes what
the desktop looks like, not what is sent.

## tdm-send on Linux

The GNOME tile runs it as the user service `tdm-send.service`, with the
options in `TDM_ARGS=` in `~/.config/tdm/sender.env` (the tile rewrites that
line when its encoder choice changes). By hand, stop the tile
first and run `~/.local/lib/tdm/tdm-send [options]`.

| Option | Default | What it does |
|---|---|---|
| `--to IP\|auto` | `auto` | As on macOS. |
| `--port N` | `5000` | First UDP port; also uses N−1 to N−3 and N−5. |
| `--size WxH` | `3840x2160` | Size of the virtual monitor in pixels. Wider than 4096 is sent as two halves side by side (two encoders, PORT and PORT+1). |
| `--native` | off | The iMac panel's own resolution, when the iMac reports it: 5120×2880 at scale 2 on the Retina 5K iMac. The tile's *Full resolution* switch. |
| `--fps N` | `60` | Refresh rate. |
| `--qp N` | `14` | Constant quality: lower is sharper and larger. |
| `--slices N` | `8` | Slices per frame; the iMac decodes them in parallel. |
| `--scale S` | `1.5` | GNOME's scale for the iMac monitor (1.5: a 2560×1440 desktop). |
| `--device PATH\|auto` | `auto` | GPU render node to encode on (`/dev/dri/renderD128`, or a `/dev/dri/by-path/...-render` path). |
| `--cabac` | off | CABAC entropy coding: a smaller stream, but the iMac decodes it about 40 % slower than the default CAVLC. |
| `--no-audio` | off | No *iMac speakers* / *iMac microphone* devices. |
| `--stats` | off | Rates and timings every 5 s. |
| `--brightness N` | the file, else the iMac's | The iMac's backlight, 0–100 %. |
| `--vsync` | the file, else off | Frames wait for the iMac's refresh: no tearing in fast motion, about 10 ms more delay. |
| `--no-vsync` | | Frames are shown at once: lowest delay, fast motion can tear. |
| `--list-gpus` | | Prints the GPUs as JSON (what the tile's menu shows) and exits. |
| `--selftest FILE` | | Encodes colour bars to FILE (H.264, Annex B) and exits: tests the GPU encoder without an iMac. |

Exit status: 0 stopped, 1 error, 2 bad option, 3 the iMac went away (the
service then waits for it again), 4 no GPU can encode.

## Settings carried by the heartbeat

Both senders read these files while streaming (about four times a second),
so changes apply at once; `--brightness`, `--vsync` and `--no-vsync` on the
command line take precedence over them. The tile writes them on Linux.

| File | Content |
|---|---|
| `~/.config/tdm/brightness` | The iMac's backlight, 0–100 (%). Absent: the iMac keeps its own level. |
| `~/.config/tdm/vsync` | `1`: frames wait for the panel's refresh (no tearing, about 10 ms later). `0` or absent: shown at once. A change restarts the iMac's receiver. |

```sh
mkdir -p ~/.config/tdm
echo 60 > ~/.config/tdm/brightness
echo 1 > ~/.config/tdm/vsync
```

## tdm-helper (Linux, root)

The tile starts it through two system services; by hand it needs `sudo`.

| Command | What it does |
|---|---|
| `tdm-helper devices --to IP` | Attaches the USB devices the iMac at IP shares (USB/IP), keeps them in sync, and detaches them on Ctrl+C. |
| `tdm-helper list IP` | Lists the USB devices the iMac at IP shares. |
| `tdm-helper boost on\|off renderDN` | Holds that GPU's video clocks at their top level (or releases them). |

## On the iMac

The iMac's settings are in `retinet.conf` on the stick (see the README's
*Settings*). On the debug image, over SSH:

| Command | What it does |
|---|---|
| `tdm-share status` | What is shared, and with whom. |
| `tdm-off`, `tdm-on` | Frees the display for manual tests, and gives it back. |
| `tdm --render out.ppm 3840x2160` | Draws the slate to a file (`TDM_IP` sets the address shown). |
| `imac-probe` | A hardware report, for bug reports. |

`tdm` starts the receiver `tdm-rx` with these variables, which also work by
hand (after `tdm-off`): `PORT` (5000), `CODEC` (`h264` or `hevc`), `W` and `H`
(stream size, for the pointer), `SENDER` (for keyframe requests and clock
probes), `TDM_TEARING=0` (wait for the refresh), `TDM_NODISPLAY=1` (receive
and decode only, printing statistics). Its statistics, end-to-end latency
included, go to `/tmp/tdm-rx.log` every 5 s.
