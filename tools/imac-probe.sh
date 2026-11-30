#!/bin/sh
# SPDX-License-Identifier: MIT
# Phase 0 hardware report for the iMac. Runs on the debug Buildroot image or on
# a Fedora live session (boot it with the kernel parameters from PLAN.md §2).
# Usage: imac-probe.sh > probe.txt
section() { printf '\n===== %s =====\n' "$1"; }
run() { printf '$ %s\n' "$*"; "$@" 2>&1 || printf '(exit %s)\n' "$?"; }

section "system"
run uname -a
run cat /proc/cmdline
grep -m1 'model name' /proc/cpuinfo
grep -c '^processor' /proc/cpuinfo
for f in product_name product_version board_name; do
	printf '%s: ' "$f"; cat "/sys/class/dmi/id/$f" 2>/dev/null || echo '?'
done

section "pci"
run lspci -nnk

section "gpu driver"
dmesg | grep -iE 'amdgpu|radeon|\[drm\]' | head -80

section "drm connectors"
for c in /sys/class/drm/card*-*; do
	[ -e "$c/status" ] || continue
	printf '%s status=%s enabled=%s\n' "${c##*/}" "$(cat "$c/status")" "$(cat "$c/enabled" 2>/dev/null)"
	head -3 "$c/modes" 2>/dev/null | sed 's/^/    mode /'
done

section "modetest connectors (TILE property)"
if command -v modetest >/dev/null; then
	modetest -M amdgpu -c 2>&1 | grep -E '^[0-9]|TILE|value:|5120|2560x2880' | head -80
else
	echo "modetest not installed"
fi

section "modetest planes (formats)"
command -v modetest >/dev/null && modetest -M amdgpu -p 2>&1 | head -80

section "backlight"
for b in /sys/class/backlight/*; do
	[ -e "$b" ] && printf '%s max=%s cur=%s\n' "${b##*/}" "$(cat "$b/max_brightness")" "$(cat "$b/brightness")"
done

section "network"
run ip link
for n in /sys/class/net/*; do
	[ -e "$n/device/driver" ] && printf '%s driver=%s\n' "${n##*/}" "$(basename "$(readlink "$n/device/driver")")"
done
command -v ethtool >/dev/null && run ethtool eth0

section "vaapi (only on distros with Mesa VA)"
command -v vainfo >/dev/null && vainfo 2>&1 | head -40 || echo "vainfo not installed"

section "memory"
run free -m
