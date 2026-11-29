#!/bin/sh
# install.sh: installs the "iMac Display" Quick Settings tile and its services
# on this machine (Fedora/Bluefin host, GNOME). Run it on the host, not inside
# the distrobox; it asks for sudo once, for the root parts.
#
#   host/install.sh              install or update
#   TDM_CONTAINER=name host/install.sh   distrobox holding the sender's
#                                        GStreamer/FFmpeg stack (default Ubuntu)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")
container=${TDM_CONTAINER:-Ubuntu}
uuid=imac-display@target-mode
user=$(id -un)

if [ -e /run/.containerenv ] || [ -e /.dockerenv ]; then
	echo "install.sh: run this on the host, e.g. distrobox-host-exec $0" >&2
	exit 1
fi

echo "== sender -> ~/.local/share/tdm/sender (runs in distrobox '$container')"
dest=$HOME/.local/share/tdm/sender
mkdir -p "$dest/zerocopy"
cp "$repo"/sender/*.py "$dest/"
cp "$repo"/sender/zerocopy/tdm-zerocopy.c "$repo"/sender/zerocopy/Makefile "$dest/zerocopy/"
distrobox enter --no-tty "$container" -- make -s -C "$dest/zerocopy"
if gpu=$(distrobox enter --no-tty "$container" -- "$dest/zerocopy/tdm-zerocopy" --probe 2>/dev/null); then
	echo "   GPU zero-copy encoding on $gpu"
else
	echo "   no GPU encoder found: the sender will use x264 on the CPU."
	echo "   Intel needs intel-media-va-driver-non-free, AMD mesa-va-drivers, in '$container';"
	echo "   NVIDIA's driver has no VA-API encoder."
fi

echo "== user service tdm-send.service"
mkdir -p "$HOME/.config/systemd/user" "$HOME/.config/tdm"
cp "$here/systemd/user/tdm-send.service" "$HOME/.config/systemd/user/"
[ -e "$HOME/.config/tdm/sender.env" ] ||
	printf 'TDM_ARGS=--encoder auto\n' >"$HOME/.config/tdm/sender.env"
grep -q '^TDM_CONTAINER=' "$HOME/.config/tdm/sender.env" ||
	printf 'TDM_CONTAINER=%s\n' "$container" >>"$HOME/.config/tdm/sender.env"
systemctl --user daemon-reload

echo "== GNOME extension $uuid"
ext=$HOME/.local/share/gnome-shell/extensions/$uuid
mkdir -p "$ext"
cp "$here/gnome-extension/$uuid/"* "$ext/"

echo "== root parts (sudo): system services, GPU boost, polkit rule"
sudo sh -eu -c "
	install -D -m 0755 '$here/tdm-gpu-boost' /usr/local/libexec/tdm/tdm-gpu-boost
	install -D -m 0755 '$repo/sender/tdm-devices.py' /usr/local/libexec/tdm/tdm-devices.py
	install -D -m 0644 '$repo/sender/nbd_attach.py' /usr/local/libexec/tdm/nbd_attach.py
	install -D -m 0644 '$here/systemd/system/tdm-gpu-boost@.service' /etc/systemd/system/tdm-gpu-boost@.service
	install -D -m 0644 '$here/systemd/system/tdm-devices@.service' /etc/systemd/system/tdm-devices@.service
	install -D -m 0644 '$here/polkit/50-tdm.rules' /etc/polkit-1/rules.d/50-tdm.rules
	install -d /etc/tdm
	printf 'TDM_USER=%s\n' '$user' >/etc/tdm/devices.env
	systemctl daemon-reload
	if command -v firewall-cmd >/dev/null && firewall-cmd --state >/dev/null 2>&1; then
		# iMac beacon (4996) and microphone (5011)
		firewall-cmd -q --permanent --add-port=4996/udp --add-port=5011/udp
		firewall-cmd -q --reload
	fi
"

if gnome-extensions enable "$uuid" 2>/dev/null; then
	echo "Done: open Quick Settings and click 'iMac Display'."
else
	echo "Done. Log out and back in once (GNOME loads new extensions at login),"
	echo "then run: gnome-extensions enable $uuid"
fi
for tool in usbip apfs-fuse; do
	command -v "$tool" >/dev/null ||
		echo "note: $tool is not installed; the device sharing needs it (rpm-ostree install ...)"
done
