# Building Retinet

## The iMac image

Needs a Linux x86-64 machine with Buildroot's usual host tools (`make`,
`gcc`, `g++`, `patch`, `perl`, `python3`, `rsync`, `cpio`, `unzip`, `bc`,
`file`, `wget`), network access, about 30 GB of free disk space, and an hour
or two for the first build.

```sh
make release    # output/release/images/retinet-imac.img
make debug      # output/debug/images/retinet-imac.img
```

The first run downloads Buildroot (pinned in the `Makefile`) into
`buildroot/` and every package's sources into `dl/`. Buildroot builds its own
cross toolchain and Rust compiler; `tdm-rx`'s crates are fetched by cargo, as
pinned in `rust/Cargo.lock`.

| Variant | Adds |
|---|---|
| `release` | Nothing: what the GitHub releases publish |
| `debug` | SSH as root **without a password** (dropbear), a console on tty1, `modetest`, `ffmpeg`, `iperf3`, `evtest`, `ethtool`, `lspci` |

Write the image to a stick:

```sh
sudo dd if=output/release/images/retinet-imac.img of=/dev/sdX bs=4M conv=fsync status=progress
```

The image is a GPT disk with one FAT32 partition labelled `RETINET`, holding
`EFI/BOOT/BOOTX64.EFI` (the kernel with the initramfs and command line
built in), `EFI/BOOT/.disk_label` and `.disk_label_2x` (the name the Mac's
Startup Manager shows under the stick) and `retinet.conf`.

### Updating a stick without rewriting it

Only `EFI/BOOT/BOOTX64.EFI` changes between builds. Copy
`output/<variant>/images/bzImage` over it, on any computer, or from the
iMac itself while it runs the debug image:

```sh
ssh root@<imac-ip> 'mkdir -p /mnt/stick && mount "$(blkid -l -o device -t LABEL=RETINET)" /mnt/stick'
ssh root@<imac-ip> 'cat > /mnt/stick/EFI/BOOT/BOOTX64.NEW && sync' < output/debug/images/bzImage
ssh root@<imac-ip> 'cd /mnt/stick/EFI/BOOT && mv BOOTX64.NEW BOOTX64.EFI && cd / && umount /mnt/stick'
```

(The debug image has no SFTP server, hence `cat` rather than `scp`.)

### Rebuilding after a change

Buildroot does not notice changed options or local sources by itself:

```sh
make -C buildroot BR2_EXTERNAL=$PWD/br2-external BR2_DL_DIR=$PWD/dl O=$PWD/output/debug \
	tdm-dirclean tdm-rx-dirclean
make debug
```

Use `<package>-dirclean` for every package whose options changed, then
`make debug` or `make release` rebuilds them and the image.

### Licenses of the image's contents

```sh
make -C buildroot BR2_EXTERNAL=$PWD/br2-external BR2_DL_DIR=$PWD/dl O=$PWD/output/release legal-info
```

collects every package's license and source in `output/release/legal-info/`.

## Testing in QEMU

```sh
tools/qemu-smoke.sh output/debug/images/retinet-imac.img
```

boots the image through UEFI (OVMF), the path the Mac firmware takes, and
forwards SSH to `localhost:2222`. `QEMU_PERIPHERALS=1` adds a USB keyboard,
a USB disk, an SD card, an HD Audio codec and, with `<workdir>/internal.img`,
a SATA disk standing in for the internal drive.

## The sender

```sh
cargo build --release --manifest-path rust/Cargo.toml -p tdm-send -p tdm-helper
cargo test --manifest-path rust/Cargo.toml
```

Needs Rust 1.89 or newer, `clang` (for bindgen) and the libva and PipeWire
development files. `host/install.sh` builds and installs everything; to try a change
without reinstalling, stop the tile and run
`rust/target/release/tdm-send --stats` in a terminal.

`tdm-rx` builds on the host too (it needs FFmpeg 6's libavcodec, libdrm,
GBM and EGL), and `TDM_NODISPLAY=1 tdm-rx` receives and decodes without a
display, printing statistics. `tdm --render slate.ppm 3840x2160` draws the
slate to a file (with DejaVu fonts installed; `TDM_IP` sets the address).

## The macOS sender

On a Mac with Rust (rustup) and the Xcode command-line tools:

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
tools/package-mac.sh     # dist/retinet-mac-universal.tar.gz
```

builds `tdm-send` for Apple silicon and Intel with
`MACOSX_DEPLOYMENT_TARGET=15.0`, joins them with `lipo` and checks that both
halves require macOS 15.0. On Linux, `cargo check --target
aarch64-apple-darwin -p tdm-send-mac` type-checks it (linking needs the
macOS SDK).

## Making a release

1. Tag the version and push the tag.
2. Build the image (`make release`), compress it
   (`xz -9 -k output/release/images/retinet-imac.img`) and take its SHA-256.
3. Publish a GitHub release for the tag with the image and its checksum.
   Publishing starts the *Release* workflow, which builds the senders
   (`tools/package-host.sh` on Ubuntu 24.04, `tools/package-mac.sh` on
   macOS), signs a build provenance attestation for each package, attaches
   `retinet-host-x86_64.tar.gz` and `retinet-mac-universal.tar.gz` with their
   checksums, and writes every checksum into the release notes.

## On the iMac (debug image)

- `ssh root@<imac-ip>` (no password).
- `tdm-off` frees the display for manual tests (`modetest`); `tdm-on`
  brings the slate back.
- `tdm-share status` lists what is shared.
- `imac-probe` prints a hardware report: attach it to bug reports.
- Logs: `/tmp/tdm-rx.log` (statistics and latency), `/var/log/messages`
  (system); `tdm` itself writes to the console.
