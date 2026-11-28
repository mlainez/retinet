#!/bin/sh
# Boots the stick image through UEFI (OVMF) in QEMU, the same path the Mac
# firmware takes: GPT -> ESP -> EFI/BOOT/BOOTX64.EFI. The guest gets an e1000
# NIC on QEMU user networking (DHCP). SSH is forwarded to localhost:2222 and the
# tdm heartbeat/video ports (UDP 4999-5003) to the same ports on localhost.
# Usage: qemu-smoke.sh output/debug/images/tdm-imac.img [workdir]
set -eu
IMG="$1"
WORK="${2:-$(mktemp -d)}"
mkdir -p "$WORK"
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$WORK/vars.fd"
cp "$IMG" "$WORK/disk.img"

exec qemu-system-x86_64 -enable-kvm -m 2048 -smp 4 -cpu host \
	-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
	-drive if=pflash,format=raw,file="$WORK/vars.fd" \
	-drive if=none,id=stick,format=raw,file="$WORK/disk.img" \
	-device qemu-xhci -device usb-storage,drive=stick \
	-netdev user,id=n0,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=udp:127.0.0.1:4999-:4999,hostfwd=udp:127.0.0.1:5000-:5000,hostfwd=udp:127.0.0.1:5001-:5001,hostfwd=udp:127.0.0.1:5002-:5002,hostfwd=udp:127.0.0.1:5003-:5003 \
	-device e1000,netdev=n0 \
	-vga std -display none \
	-monitor unix:"$WORK/monitor.sock",server,nowait \
	-serial file:"$WORK/serial.log"
