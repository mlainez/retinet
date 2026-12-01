#!/bin/sh
# SPDX-License-Identifier: MIT
# On macOS: builds the macOS sender for Apple silicon and Intel, joins them
# into one universal binary that runs on macOS 15 and newer, and packs it as
# retinet-mac-universal.tar.gz (and its .sha256).
#   tools/package-mac.sh [outdir]      (default dist/)
set -eu
repo=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$repo/dist}
name=retinet-mac-universal.tar.gz
export MACOSX_DEPLOYMENT_TARGET=15.0

for t in aarch64-apple-darwin x86_64-apple-darwin; do
	cargo build --release --locked --manifest-path "$repo/rust/Cargo.toml" -p tdm-send-mac --target "$t"
done

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/retinet-mac"
lipo -create -output "$stage/retinet-mac/tdm-send" \
	"$repo/rust/target/aarch64-apple-darwin/release/tdm-send-mac" \
	"$repo/rust/target/x86_64-apple-darwin/release/tdm-send-mac"
lipo -info "$stage/retinet-mac/tdm-send"
# Both slices must target macOS 15.0.
for a in arm64 x86_64; do
	min=$(otool -arch "$a" -l "$stage/retinet-mac/tdm-send" | awk '/LC_BUILD_VERSION/ { f = 1 } f && $1 == "minos" { print $2; exit }')
	echo "$a: minimum macOS $min"
	[ "$min" = 15.0 ] || { echo "package-mac.sh: $a targets macOS $min, not 15.0" >&2; exit 1; }
done
cp "$repo/LICENSE" "$repo/README.md" "$stage/retinet-mac/"
(cd "$stage/retinet-mac" && shasum -a 256 tdm-send >SHA256SUMS)

mkdir -p "$out"
cp "$stage/retinet-mac/SHA256SUMS" "$out/binaries-mac.sha256"
tar -C "$stage" -czf "$out/$name" retinet-mac
(cd "$out" && shasum -a 256 "$name" >"$name.sha256")
echo "$out/$name"
