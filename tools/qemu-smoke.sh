#!/bin/sh
# SPDX-License-Identifier: MIT
# Boots the stick image through UEFI (OVMF) in QEMU, the same path the Mac
# firmware takes: GPT -> ESP -> EFI/BOOT/BOOTX64.EFI. The guest gets an e1000
# NIC on QEMU user networking (DHCP). Forwarded to localhost: SSH on 2222, the
# cursor, heartbeat and video ports (UDP 4997, 4999, 5000), speakers (UDP
# 5010), USB/IP (TCP 3240) and SMB (guest 445 on 4445). The guest reaches the
# host as 10.0.2.2, so the microphone stream arrives on the host's UDP 5011.
#
# QEMU_PERIPHERALS=1 adds what tdm-share exports: a USB keyboard, a USB disk,
# an SD card (FAT, from $WORK/sd.img if present), an HD Audio codec and, when
# $WORK/internal.img exists, a SATA disk standing in for the internal drive.
# Usage: qemu-smoke.sh output/debug/images/retinet-imac.img [workdir]
set -eu
IMG="$1"
WORK="${2:-$(mktemp -d)}"
mkdir -p "$WORK"
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$WORK/vars.fd"
cp "$IMG" "$WORK/disk.img"

FWD="hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp:127.0.0.1:3240-:3240,hostfwd=tcp:127.0.0.1:4445-:445"
for p in 4997 4999 5000 5010; do
	FWD="$FWD,hostfwd=udp:127.0.0.1:$p-:$p"
done

set --
if [ "${QEMU_PERIPHERALS:-0}" = 1 ]; then
	[ -f "$WORK/usbdisk.img" ] || truncate -s 64M "$WORK/usbdisk.img"
	[ -f "$WORK/sd.img" ] || truncate -s 64M "$WORK/sd.img"
	set -- \
		-device usb-kbd \
		-drive if=none,id=usbdisk,format=raw,file="$WORK/usbdisk.img" \
		-device usb-storage,drive=usbdisk,removable=on \
		-device sdhci-pci \
		-drive if=none,id=sd,format=raw,file="$WORK/sd.img" \
		-device sd-card,drive=sd \
		-audiodev none,id=snd0 -device intel-hda -device hda-duplex,audiodev=snd0
	# A non-removable SATA disk standing in for the iMac's internal drive.
	if [ -f "$WORK/internal.img" ]; then
		set -- "$@" -device ahci,id=ahci \
			-drive if=none,id=internal,format=raw,file="$WORK/internal.img" \
			-device ide-hd,drive=internal,bus=ahci.0
	fi
fi

exec qemu-system-x86_64 -enable-kvm -m 2048 -smp 4 -cpu host \
	-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
	-drive if=pflash,format=raw,file="$WORK/vars.fd" \
	-drive if=none,id=stick,format=raw,file="$WORK/disk.img" \
	-device qemu-xhci -device usb-storage,drive=stick \
	-netdev user,id=n0,"$FWD" -device e1000,netdev=n0 \
	-vga std -display none \
	-monitor unix:"$WORK/monitor.sock",server,nowait \
	-serial file:"$WORK/serial.log" \
	"$@"
