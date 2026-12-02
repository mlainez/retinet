# Using Retinet from a Mac

A Mac extends its desktop to the iMac with **Retinet.app**, a menu bar app,
or with the `tdm-send` command line. The iMac appears in System Settings →
Displays as a Retina monitor named *iMac (Retinet)*, with the usual
"looks like" sizes, at 3840 × 2160 pixels or the panel's full
5120 × 2880, and its disks and SD card mount in Finder while it streams.

## What you need

- **macOS 15 Sequoia or newer** (15, 26 and 27 today: the versions Apple
  still updates), on an Apple silicon or Intel Mac. One universal app runs
  on both. Tested on a MacBook Pro 13-inch 2017 (MacBookPro14,2, Intel)
  running Sequoia through OpenCore Legacy Patcher.
- The iMac booted from a Retinet stick (see the
  [README](../README.md#quick-start)), on the same network. Gigabit
  Ethernet works best; the picture is up to 50 Mb/s by default.

## Install

```sh
curl -fL https://github.com/mlainez/retinet/releases/latest/download/retinet-mac-universal.tar.gz | tar xz
xattr -dr com.apple.quarantine retinet-mac/Retinet.app
mv retinet-mac/Retinet.app /Applications/
open /Applications/Retinet.app
```

Retinet.app is signed ad hoc, not notarized by Apple: macOS refuses to open
an app like that while it carries the quarantine flag that downloads get.
The `xattr` line removes that flag from Retinet.app alone, before its first
launch; Gatekeeper keeps checking every other app. `retinet-mac/` also holds
the command-line sender, `tdm-send`.

Each release lists the SHA-256 of its downloads and of the programs in
them: `shasum -a 256 -c SHA256SUMS` in `retinet-mac/` checks the programs.
GitHub signs a build attestation for the package: `gh attestation verify
retinet-mac-universal.tar.gz -R mlainez/retinet` checks that it was built
by this repository.

### If macOS still refuses to open it

`open` fails with `_LSOpenURLsWithCompletionHandler() failed with error
-10673`, or Finder says Retinet cannot be opened, when Retinet was opened
once before its quarantine flag was removed: macOS keeps it on hold until
you approve it.

1. System Settings → Privacy & Security → **Open Anyway**, next to
   *"Retinet" was blocked*.
2. Open Retinet again and answer **Open** to the last question.
3. If that question never appears and the error stays, the dialog is stuck
   off screen: run `killall CoreServicesUIAgent` (macOS restarts it at
   once), open Retinet again, and answer **Open**.

## First start

Retinet sits in the menu bar, as a monitor icon, with no Dock icon. Choose
turn on **iMac Display**. The first time, macOS may ask two things:

- **Find devices on your local network**: allow it. Without it Retinet
  never finds the iMac (it stays at *Looking for an iMac…*). To change it
  later: System Settings → Privacy & Security → Local Network → Retinet.
- **Record this computer's screen and audio**: allow it in System Settings
  → Privacy & Security → Screen & System Audio Recording, then turn
  **iMac Display** on again. macOS may ask to quit and reopen Retinet for
  the permission to apply.
- **System Audio Recording**, to move the Mac's sound to the iMac's
  speakers (same place in System Settings). Without it the Mac's sound
  plays on both.

A few seconds later the iMac shows your Mac's extended desktop. Arrange it
in System Settings → Displays, like any monitor.

## The menu

| Item | What it does |
|---|---|
| **iMac Display** | The switch streams, or stops. Under it, two lines: *Looking for an iMac…*, *Connecting…*, then *Streaming to* the iMac's address with frames per second, megabits per second and 4K or 5K; or the error that stopped it (point at it to read all of it). While streaming is on, Retinet keeps it going: if the iMac restarts or the network drops, it streams again as soon as the iMac is back. |
| **Brightness** | The iMac's backlight, applied at once. |
| **Smooth video** | Frames wait for the iMac panel's refresh: no tearing in fast motion, about 10 ms more delay. Off, frames are shown at once. |
| **Mac sound on the iMac** | On by default: what the Mac plays moves to the iMac's speakers, about 50 ms later, and the Mac's own speakers go quiet until streaming stops (a Core Audio tap). Without the System Audio Recording permission it plays on both. Changing it restarts the stream. |
| **Mount iMac disks** | On by default; the line under it counts the disks in Finder. See below. |
| **Resolution** | The 4K \| 5K control: **4K** (3840 × 2160, the default) or **5K**, the panel's own 5120 × 2880: every pixel of the panel, sent as two halves by two encoders. 5K needs an iMac image that reports its panel (0.3 and later); otherwise Retinet streams 4K. |
| **Refresh rate** | 60 Hz (default) or 30 Hz. |
| **Bitrate** | 20, 50 (default) or 100 Mb/s. Higher is sharper in busy pictures and costs more network. |
| **Open at login** | Opens Retinet when you log in. Streaming starts when you turn it on. |
| **Quit Retinet** | Stops streaming, unmounts the iMac's disks and quits. |

Resolution, refresh rate and bitrate restart the stream (a second or two
of black).

How large the desktop looks on the iMac is set where it is for any display:
System Settings → Displays → *iMac (Retinet)*, from *larger text*
(1280 × 720) to *more space* (2560 × 1440 in 4K, 3200 × 1800 in 5K). macOS
renders it at twice that size and Retinet scales it to the stream, as for a
display with a cable; macOS remembers the choice. Retinet keeps them in `~/.config/tdm/mac.conf`; brightness and
smooth video in `~/.config/tdm/brightness` (0–100) and
`~/.config/tdm/vsync` (1 or 0), which the command line reads too.

## The iMac's disks

With **Mount iMac disks** on, a few seconds after streaming starts the
iMac's disks appear in Finder's sidebar, under Locations, and on the
desktop if Finder shows connected servers there:

| On the iMac | In Finder |
|---|---|
| Internal disks | One volume per partition, named after it (*Macintosh HD*, …) |
| SD card | *SD Card* followed by the card's label, when a card is in |
| The Retinet stick | *Retinet*, with `retinet.conf`, the iMac's settings |

They are network volumes (SMB, as guest), read-write or read-only as the
[sharing table](../README.md#sharing-the-imacs-peripherals) says: a macOS
installation on the iMac is read-only, FAT, exFAT, NTFS and ext4 disks are
writable. They are unmounted when streaming stops, when you quit Retinet,
or when the iMac goes away. A volume you eject stays ejected until
streaming starts again. If they cannot be mounted, the line under **Mount iMac disks** says
why.

Large copies share the network with the picture and slow it down while
they run.

## Settings on the iMac

The iMac lends its USB devices (keyboard, trackpad, camera, Bluetooth,
anything plugged into it) to the computer that streams, and a Mac cannot
receive them (see below). If you stream only from Macs, set this in
`retinet.conf` (in the *Retinet* volume while you stream, or on the stick
from any computer) so the iMac keeps them:

```
SHARE_USB=no
```

It applies at the next connection. The other settings are listed in the
[README](../README.md#settings).

## What a Mac does not get

- **The iMac's USB devices** (keyboard, trackpad, camera, Bluetooth,
  anything plugged into its ports): see [why](#why-no-usb-devices-on-a-mac)
  below. Storage plugged into the iMac's USB ports and the SD card still
  reach the Mac, as disks.
- **The iMac's microphone.** An app can only add a microphone to macOS
  with an audio driver (an Audio Server plug-in) that Apple expects to be
  signed by a registered developer. (The Mac's sound does play on the
  iMac's speakers: see the menu's *Mac sound on the iMac*.)
- **The same latency as from Linux.** VideoToolbox encodes each frame as
  one slice, which the iMac cannot spread across its cores. (The pointer
  does move at full rate: it travels apart from the picture, to the
  iMac's hardware cursor, as from Linux.)

### Why no USB devices on a Mac

Linux receives the iMac's USB devices over USB/IP, the standard protocol
for USB over a network: its kernel has the client (`vhci-hcd`), which
makes each remote device appear as if plugged in. macOS has no USB/IP
client, in any version so far, and there is none to install: the
open-source USB/IP projects for macOS (in Homebrew and elsewhere) are
servers, which share a Mac's own devices, not clients.

One supported way to build a client exists: in recent macOS versions, an
app can create a virtual USB host controller with Apple's
`IOUSBHostControllerInterface`, no kernel extension needed. But macOS only
lets an app use it with an entitlement
(`com.apple.developer.usb.host-controller-interface`) that Apple grants
case by case, on request, to members of its paid developer program, for
an app signed with their Developer ID and notarized. Retinet is free,
open source and signed ad hoc, so it cannot use it.

The other routes were weighed and set aside:

- **Turning off System Integrity Protection and AMFI's checks** on the Mac
  would let an unsigned app use that entitlement, at the cost of the
  Mac's security for everything, and could not be asked of anyone else.
- **VirtualHere**, a commercial alternative whose Mac client is signed by
  its maker, uses its own protocol, is free for one device only, cannot be
  bundled with Retinet, and does not carry webcams or microphones on
  macOS.
- **Bridging device by device** (the iMac as a Bluetooth keyboard,
  trackpad and headset for the Mac, or its input forwarded over the
  network) would bring the keyboard and trackpad, but not the camera or
  arbitrary USB devices.

Should Apple open that entitlement, or macOS gain a USB/IP client of its
own, nothing changes on the iMac: it already serves standard USB/IP, and
only a Mac client would be written. Meanwhile, set `SHARE_USB=no` in the
settings (see above) so the iMac keeps its keyboard, trackpad and camera
while a Mac streams.

## From Terminal

`retinet-mac/tdm-send` streams until Ctrl+C, with the same settings as
options (`--native`, `--points`, `--fps`, `--bitrate`, `--brightness`, `--vsync`,
`--stats`, …); see the [command-line reference](cli.md#tdm-send-on-macos),
with things to try when testing. Terminal needs the screen recording
permission then. It does not mount the iMac's disks: Finder → Go →
Connect to Server → `smb://<imac-ip>`, as guest. Exit status 3 means the
iMac went away.

## Troubleshooting

| Problem | What to check |
|---|---|
| macOS refuses to open Retinet (error -10673) | [If macOS still refuses to open it](#if-macos-still-refuses-to-open-it) |
| *Looking for an iMac…* never ends | The Local Network permission (above); both on the same network, the iMac showing *No signal* and its address. The iMac announces itself on UDP 4996. |
| *Error:* about screen recording | The permission (above), then quit and reopen Retinet. |
| *software encoder* under iMac Display | VideoToolbox found no hardware H.264 encoder for this size: choose 4K, or 30 Hz. |
| Fewer frames per second than expected | The frame rate under iMac Display counts frames macOS delivers, and macOS only sends one when the screen changes: drag a window to see the maximum. `tdm-send --stats` also shows the encoding time. |
| 5K stutters in full-screen animations on an Intel Mac | Its GPU draws the 5K desktop and shares the H.264 work: a 2017 MacBook Pro sends about 45 fps dragging a window but 10 to 20 during full-screen animations. Choose 4K. `tdm-send --bench` measures the encoder alone. |
| *Error:* under Mount iMac disks | `smbutil view -G //<imac-ip>` lists what the iMac shares; `SHARE_DISKS=no` in `retinet.conf` turns the sharing off. |

## Uninstall

Quit Retinet (turn off **Open at login** first), delete
`/Applications/Retinet.app`, and remove `~/.config/tdm/` if no other Retinet
sender uses it. To also remove the permissions: System Settings → Privacy &
Security → Screen & System Audio Recording and Local Network.
