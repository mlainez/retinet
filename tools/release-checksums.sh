#!/bin/sh
# SPDX-License-Identifier: MIT
# Rewrites the "## Checksums" section of a GitHub release's notes from the
# .sha256 files attached to it and dist/binaries*.sha256 (the binaries inside
# the sender packages). Run by the Release workflow after it attaches the
# packages; needs gh with write access.
#   tools/release-checksums.sh <tag> [distdir]
set -eu
tag=$1
dist=${2:-dist}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

gh release download "$tag" -p '*.sha256' -D "$work"
gh release view "$tag" --json body -q .body | sed '/^## Checksums$/,$d' >"$work/notes.md"
{
	echo '## Checksums'
	echo
	echo 'SHA-256 of each download:'
	echo
	echo '```'
	cat "$work"/*.sha256
	echo '```'
	if [ -f "$dist/binaries.sha256" ]; then
		echo
		echo 'of the binaries inside `retinet-host-x86_64.tar.gz` (check with'
		echo '`sha256sum -c SHA256SUMS` in the unpacked `retinet/` folder):'
		echo
		echo '```'
		cat "$dist/binaries.sha256"
		echo '```'
	fi
	if [ -f "$dist/binaries-mac.sha256" ]; then
		echo
		echo 'and of the binaries inside `retinet-mac-universal.tar.gz` (check with'
		echo '`shasum -a 256 -c SHA256SUMS` in the unpacked `retinet-mac/` folder):'
		echo
		echo '```'
		cat "$dist/binaries-mac.sha256"
		echo '```'
	fi
	echo
	echo 'The sender packages are built by this repository'"'"'s Release'
	echo 'workflow, which signs a build provenance attestation for each. To check'
	echo 'that a file is the one GitHub built from this repository:'
	echo
	echo '```sh'
	echo 'gh attestation verify retinet-host-x86_64.tar.gz -R mlainez/retinet'
	echo 'gh attestation verify retinet-mac-universal.tar.gz -R mlainez/retinet'
	echo '```'
} >>"$work/notes.md"
gh release edit "$tag" --notes-file "$work/notes.md"
