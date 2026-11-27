#!/bin/sh
# Keep only GPU firmware for the 2014/2015 iMac 5K GPUs (Pitcairn, Tonga) and
# the small SI/CIK shared blobs; the full amdgpu/radeon sets are >100 MB.
set -eu
TARGET_DIR="$1"
FW="$TARGET_DIR/lib/firmware"

for d in amdgpu radeon; do
	[ -d "$FW/$d" ] || continue
	find "$FW/$d" -type f \
		! -name 'pitcairn*' ! -name 'PITCAIRN*' \
		! -name 'tonga*' ! -name 'TONGA*' \
		! -name 'si58*' ! -name 'hainan*' ! -name 'HAINAN*' \
		-delete
done
find "$FW" -xtype l -delete
