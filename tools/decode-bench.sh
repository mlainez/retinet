#!/bin/sh
# Runs on the iMac (debug image or Fedora live). Measures CPU decode speed of
# the clips from make-bench-clips.sh: the full 5K frame with all cores, and the
# four quadrants decoded in parallel with one thread each (the tdm design).
# 60 fps or more on the quadrant line means 5K60 is feasible.
# Usage: decode-bench.sh [clipdir]
set -u
DIR="${1:-bench-clips}"

fps_of() { # file threads -> decoded fps
	frames=$(ffprobe -v error -count_frames -select_streams v:0 \
		-show_entries stream=nb_read_frames -of csv=p=0 "$1")
	rtime=$(ffmpeg -hide_banner -nostats -benchmark -threads "$2" -i "$1" -f null - 2>&1 |
		sed -n 's/.*rtime=\([0-9.]*\)s.*/\1/p')
	[ -n "$rtime" ] || return 1
	echo "$frames $rtime" | awk '{ printf "%.1f", $1 / $2 }'
}

printf '%-6s %-22s %-22s\n' codec "full 5K (all threads)" "4 quadrants (1 thr each)"
for ext in hevc h264 ivf; do
	case $ext in hevc) c=hevc ;; h264) c=h264 ;; ivf) c=av1 ;; esac
	[ -f "$DIR/q0-$c.$ext" ] || continue
	full="n/a"
	[ -f "$DIR/full-$c.$ext" ] && full="$(fps_of "$DIR/full-$c.$ext" 0) fps"
	tmp=$(mktemp -d)
	for q in 0 1 2 3; do
		(echo "$(fps_of "$DIR/q$q-$c.$ext" 1)" >"$tmp/$q") &
	done
	wait
	slowest=$(cat "$tmp"/0 "$tmp"/1 "$tmp"/2 "$tmp"/3 | tr ' ' '\n' | sort -n | head -1)
	rm -rf "$tmp"
	printf '%-6s %-22s %-22s\n' "$c" "$full" "$slowest fps (slowest)"
done
