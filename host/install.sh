#!/bin/sh
# SPDX-License-Identifier: MIT
# install.sh: installs Retinet's sender side on this machine (GNOME on any
# distribution): the "iMac Display" Quick Settings tile, the sender
# (tdm-send) and the root helper (tdm-helper). Run it on the host, not inside a container; it asks for
# sudo once, for the root parts.
#
#   host/install.sh                      install or update; from the release
#                                        download it uses the prebuilt
#                                        binaries in bin/, from a source tree
#                                        it builds them
#   TDM_CONTAINER=name host/install.sh   distrobox to build in when this host
#                                        lacks cargo or the build headers
#                                        (default: the first one that has
#                                        them)
#
# Building needs Rust 1.89 or newer, clang (libclang) and the libva and
# libpipewire-0.3 development headers. The binaries need only glibc,
# libpipewire, libva and libdrm at run time, which every GNOME desktop has.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")
uuid=retinet@mlainez.github.io
user=$(id -un)
lib=$HOME/.local/lib/tdm

if [ -e /run/.containerenv ] || [ -e /.dockerenv ]; then
	echo "install.sh: run this on the host, e.g. distrobox-host-exec $0" >&2
	exit 1
fi

echo "== tdm-send and tdm-helper"
# The release download carries them prebuilt in bin/; a source tree
# builds them.
if [ -x "$repo/bin/tdm-send" ] && [ -x "$repo/bin/tdm-helper" ]; then
	echo "   (prebuilt)"
	bin=$repo/bin
else
	# rustup's cargo first: distributions often package an older Rust. The
	# sender needs Rust 1.89 or newer.
	rust_path='PATH="$HOME/.cargo/bin:$PATH"; export PATH;'
	build="$rust_path cargo build --release --locked --manifest-path '$repo/rust/Cargo.toml' -p tdm-send -p tdm-helper"
	can_build="$rust_path"' command -v cargo >/dev/null && command -v clang >/dev/null &&
		pkg-config --exists libva libva-drm libpipewire-0.3 &&
		v=$(rustc --version | cut -d" " -f2) &&
		[ "$(printf "%s\n" 1.89.0 "$v" | sort -V | head -n1)" = 1.89.0 ]'
	container=${TDM_CONTAINER:-}
	if [ -z "$container" ] && ! sh -c "$can_build" 2>/dev/null && command -v distrobox >/dev/null; then
		for c in $(distrobox list --no-color 2>/dev/null | awk -F'|' 'NR > 1 { gsub(/ /, "", $2); print $2 }'); do
			if distrobox enter --no-tty "$c" -- sh -c "$can_build" 2>/dev/null; then
				container=$c
				break
			fi
		done
	fi
	if [ -z "$container" ] && sh -c "$can_build" 2>/dev/null; then
		sh -c "$build"
	elif [ -n "$container" ]; then
		echo "   (in distrobox '$container': this host lacks cargo, clang or the headers)"
		distrobox enter --no-tty "$container" -- sh -c "$build"
	else
		echo "install.sh: cannot build here: it needs Rust 1.89 or newer, clang and" >&2
		echo "the libva and libpipewire-0.3 development headers, on this host or in" >&2
		echo "a distrobox (set TDM_CONTAINER to pick one). If your distribution's" >&2
		echo "Rust is older, install rustup:" >&2
		echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y" >&2
		exit 1
	fi
	bin=$repo/rust/target/release
fi

echo "== sender -> $lib/tdm-send"
install -D -m 0755 "$bin/tdm-send" "$lib/tdm-send"
"$lib/tdm-send" --list-gpus | tr ',' '\n' | grep -E '"name"|"can_encode"|"reason"' | paste - - - |
	sed 's/^/   /; s/"//g'
rm -rf "$HOME/.local/share/tdm/sender" # the earlier Python sender

echo "== user service tdm-send.service"
mkdir -p "$HOME/.config/systemd/user" "$HOME/.config/tdm"
cp "$here/systemd/user/tdm-send.service" "$HOME/.config/systemd/user/"
rm -f "$HOME/.config/systemd/user/tdm-send.service.d/rust-test.conf"
rmdir "$HOME/.config/systemd/user/tdm-send.service.d" 2>/dev/null || true
env=$HOME/.config/tdm/sender.env
# Options of the earlier sender (--encoder, TDM_CONTAINER) are dropped;
# the tile writes TDM_ARGS again when its encoder choice changes.
if [ -e "$env" ]; then
	sed -i -e '/^TDM_CONTAINER=/d' -e 's/^TDM_ARGS=.*--encoder.*/TDM_ARGS=/' "$env"
else
	printf 'TDM_ARGS=\n' >"$env"
fi
systemctl --user daemon-reload

echo "== GNOME extension $uuid"
# The extension's earlier UUID
gnome-extensions disable imac-display@target-mode 2>/dev/null || true
rm -rf "$HOME/.local/share/gnome-shell/extensions/imac-display@target-mode"
ext=$HOME/.local/share/gnome-shell/extensions/$uuid
mkdir -p "$ext"
cp "$here/gnome-extension/$uuid/"* "$ext/"

echo "== root parts (sudo): tdm-helper, system services, polkit rule"
sudo sh -eu -c "
	install -D -m 0755 '$bin/tdm-helper' /usr/local/libexec/tdm/tdm-helper
	# the earlier Python helper and shell boost script
	rm -rf /usr/local/libexec/tdm/tdm-devices.py /usr/local/libexec/tdm/nbd_attach.py \
		/usr/local/libexec/tdm/tdm-gpu-boost /usr/local/libexec/tdm/__pycache__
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

# GNOME on Wayland discovers new extensions only at login, so enabling by
# name fails on a first install; listing it in enabled-extensions makes the
# next login load it. The earlier UUID leaves the list.
if gnome-extensions enable "$uuid" 2>/dev/null; then
	echo "Done: open Quick Settings and click 'iMac Display'."
else
	list=$(gsettings get org.gnome.shell enabled-extensions 2>/dev/null) || list="[]"
	list=$(printf '%s' "$list" | sed -e 's/^@as //' \
		-e "s/'imac-display@target-mode'//" -e 's/, *,/,/g' -e 's/\[ *, */[/' -e 's/ *, *\]/]/')
	case $list in
		*"'$uuid'"*) ;;
		"[]") list="['$uuid']" ;;
		*) list="${list%]}, '$uuid']" ;;
	esac
	gsettings set org.gnome.shell enabled-extensions "$list"
	echo "Done. Log out and back in once (GNOME loads new extensions at login);"
	echo "the 'iMac Display' tile is then in Quick Settings."
fi
