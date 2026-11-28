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

# tdm owns the screen: started after rcS (network up) and restarted if it dies.
INITTAB="$TARGET_DIR/etc/inittab"
grep -q '/usr/bin/tdm' "$INITTAB" ||
	sed -i '/^# Stuff to do before rebooting/i # Target-display supervisor\n::respawn:/usr/bin/tdm\n' "$INITTAB"

# Bring-up tools and the prototype receiver.
SRC="$BR2_EXTERNAL_TDM_PATH/.."
install -D -m 0755 "$SRC/tools/imac-probe.sh" "$TARGET_DIR/usr/bin/imac-probe"
install -D -m 0755 "$SRC/tools/decode-bench.sh" "$TARGET_DIR/usr/bin/decode-bench"
install -D -m 0755 "$SRC/receiver/proto/rx-gst.sh" "$TARGET_DIR/usr/bin/rx-gst"
