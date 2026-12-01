#!/bin/sh
# SPDX-License-Identifier: MIT
# Builds tdm-send and tdm-helper and packs them with the sender-side files
# into retinet-host-x86_64.tar.gz (and its .sha256), the download that
# host/install.sh installs without compiling. Release builds run on Ubuntu
# 24.04, so the binaries need glibc 2.39 or newer.
#   tools/package-host.sh [outdir]      (default dist/)
set -eu
repo=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$repo/dist}
name=retinet-host-x86_64.tar.gz

cargo build --release --locked --manifest-path "$repo/rust/Cargo.toml" -p tdm-send -p tdm-helper

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/retinet/bin"
cp "$repo/rust/target/release/tdm-send" "$repo/rust/target/release/tdm-helper" "$stage/retinet/bin/"
cp -r "$repo/host" "$repo/LICENSE" "$repo/README.md" "$stage/retinet/"
# Checksums of the binaries, inside the package (sha256sum -c SHA256SUMS
# in retinet/) and next to it for the release notes.
(cd "$stage/retinet" && sha256sum bin/tdm-send bin/tdm-helper >SHA256SUMS)

mkdir -p "$out"
cp "$stage/retinet/SHA256SUMS" "$out/binaries.sha256"
tar -C "$stage" -czf "$out/$name" retinet
(cd "$out" && sha256sum "$name" >"$name.sha256")
echo "$out/$name"
