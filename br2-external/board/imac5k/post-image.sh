#!/bin/sh
# SPDX-License-Identifier: MIT
# Build retinet-imac.img: GPT + one FAT32 EFI system partition holding the kernel
# (EFI stub, initramfs and command line built in) as EFI/BOOT/BOOTX64.EFI,
# and the settings file retinet.conf.
set -eu
BOARD_DIR="$(dirname "$0")"

mkdir -p "$BINARIES_DIR/efi-part/EFI/BOOT"
cp "$BINARIES_DIR/bzImage" "$BINARIES_DIR/efi-part/EFI/BOOT/BOOTX64.EFI"
cp "$BOARD_DIR/retinet.conf" "$BINARIES_DIR/efi-part/retinet.conf"

support/scripts/genimage.sh -c "$BOARD_DIR/genimage.cfg"

echo "Image: $BINARIES_DIR/retinet-imac.img"
echo "EFI binary: $(du -h "$BINARIES_DIR/efi-part/EFI/BOOT/BOOTX64.EFI" | cut -f1)"
