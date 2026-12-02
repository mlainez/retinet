#!/bin/sh
# SPDX-License-Identifier: MIT
# On macOS: builds the macOS sender for Apple silicon and Intel, joins each
# program into one universal binary that runs on macOS 15 and newer, and packs
# Retinet.app (the menu bar app, signed ad hoc) and tdm-send (the command
# line) as retinet-mac-universal.tar.gz (and its .sha256).
#   tools/package-mac.sh [outdir]      (default dist/)
set -eu
repo=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$repo/dist}
name=retinet-mac-universal.tar.gz
export MACOSX_DEPLOYMENT_TARGET=15.0
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$repo/rust/tdm-send-mac/Cargo.toml")

for t in aarch64-apple-darwin x86_64-apple-darwin; do
	cargo build --release --locked --manifest-path "$repo/rust/Cargo.toml" -p tdm-send-mac --target "$t"
done

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
dir=$stage/retinet-mac
app=$dir/Retinet.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

# universal <bin> <dest>
universal() {
	lipo -create -output "$2" \
		"$repo/rust/target/aarch64-apple-darwin/release/$1" \
		"$repo/rust/target/x86_64-apple-darwin/release/$1"
	lipo -info "$2"
	# Both slices must target macOS 15.0.
	for a in arm64 x86_64; do
		min=$(otool -arch "$a" -l "$2" | awk '/LC_BUILD_VERSION/ { f = 1 } f && $1 == "minos" { print $2; exit }')
		echo "$a: minimum macOS $min"
		[ "$min" = 15.0 ] || { echo "package-mac.sh: $1 ($a) targets macOS $min, not 15.0" >&2; exit 1; }
	done
}
universal tdm-send-mac "$dir/tdm-send"
universal retinet-app "$app/Contents/MacOS/Retinet"

# The icon, from the 1024-pixel master, at every size macOS asks for.
iconset=$stage/AppIcon.iconset
mkdir -p "$iconset"
for s in 16 32 128 256 512; do
	sips -z "$s" "$s" "$repo/rust/tdm-send-mac/assets/AppIcon.png" --out "$iconset/icon_${s}x${s}.png" >/dev/null
	d=$((s * 2))
	sips -z "$d" "$d" "$repo/rust/tdm-send-mac/assets/AppIcon.png" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns -o "$app/Contents/Resources/AppIcon.icns" "$iconset"

cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Retinet</string>
	<key>CFBundleDisplayName</key><string>Retinet</string>
	<key>CFBundleIdentifier</key><string>io.github.mlainez.retinet</string>
	<key>CFBundleExecutable</key><string>Retinet</string>
	<key>CFBundleIconFile</key><string>AppIcon</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>$version</string>
	<key>CFBundleVersion</key><string>$version</string>
	<key>LSMinimumSystemVersion</key><string>15.0</string>
	<key>LSUIElement</key><true/>
	<key>NSLocalNetworkUsageDescription</key><string>Retinet finds the iMac on your network and streams your screen to it.</string>
	<key>NSAudioCaptureUsageDescription</key><string>Retinet plays your Mac's sound on the iMac's speakers while it streams.</string>
	<key>NSHumanReadableCopyright</key><string>MIT License</string>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist"
# Ad hoc: no developer identity, so Gatekeeper asks once on first launch.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

cp "$repo/LICENSE" "$repo/README.md" "$dir/"
(cd "$dir" && shasum -a 256 tdm-send Retinet.app/Contents/MacOS/Retinet >SHA256SUMS)

mkdir -p "$out"
cp "$dir/SHA256SUMS" "$out/binaries-mac.sha256"
tar -C "$stage" -czf "$out/$name" retinet-mac
(cd "$out" && shasum -a 256 "$name" >"$name.sha256")
echo "$out/$name"
