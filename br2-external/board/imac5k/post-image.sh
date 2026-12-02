#!/bin/sh
# SPDX-License-Identifier: MIT
# Build retinet-imac.img: GPT + one FAT32 EFI system partition holding the kernel
# (EFI stub, initramfs and command line built in) as EFI/BOOT/BOOTX64.EFI,
# the settings file retinet.conf and the backgrounds folder.
set -eu
BOARD_DIR="$(dirname "$0")"

mkdir -p "$BINARIES_DIR/efi-part/EFI/BOOT"
cp "$BINARIES_DIR/bzImage" "$BINARIES_DIR/efi-part/EFI/BOOT/BOOTX64.EFI"
cp "$BOARD_DIR/retinet.conf" "$BINARIES_DIR/efi-part/retinet.conf"
rm -rf "$BINARIES_DIR/efi-part/backgrounds"
cp -r "$BOARD_DIR/backgrounds" "$BINARIES_DIR/efi-part/backgrounds"
# "Retinet" under the stick in the Mac's Startup Manager (Option key):
# Apple's label format (1 = paletted; width, height as big-endian u16; one
# palette index per pixel), 12 and 24 pixels high, rendered in DejaVu Sans.
cp "$BOARD_DIR/boot-label/disk_label" "$BINARIES_DIR/efi-part/EFI/BOOT/.disk_label"
cp "$BOARD_DIR/boot-label/disk_label_2x" "$BINARIES_DIR/efi-part/EFI/BOOT/.disk_label_2x"

support/scripts/genimage.sh -c "$BOARD_DIR/genimage.cfg"

echo "Image: $BINARIES_DIR/retinet-imac.img"
echo "EFI binary: $(du -h "$BINARIES_DIR/efi-part/EFI/BOOT/BOOTX64.EFI" | cut -f1)"
