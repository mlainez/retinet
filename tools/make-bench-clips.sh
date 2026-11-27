#!/bin/sh
# Runs on the sender. Builds 5K desktop-like test clips (scrolling text at 2x
# HiDPI) and encodes them on the sender's GPU the way tdm-send will: no
# B-frames, CBR, one full frame and four 2560x1440 quadrants per codec.
# Usage: make-bench-clips.sh [outdir] [seconds]
set -eu
OUT="${1:-bench-clips}"
SECS="${2:-10}"
DEV="${VAAPI_DEVICE:-/dev/dri/renderD128}"
W=5120
H=2880
QBITRATE="${QBITRATE:-30M}"
FBITRATE="${FBITRATE:-120M}"

mkdir -p "$OUT"
TEXT="$OUT/page.txt"
# Real-world text: source files and man pages, repeated to fill a tall page.
{ for i in 1 2 3; do
	find /usr/include -name '*.h' -size -40k 2>/dev/null | head -40 | xargs cat 2>/dev/null
done; } | cut -c1-150 | head -1200 >"$TEXT"

SRC="$OUT/source-5k.nut"
if [ ! -f "$SRC" ]; then
	# A 5120x12000 page of 28px text, scrolled at 900 px/s, then a static second.
	ffmpeg -hide_banner -loglevel error -y \
		-f lavfi -i "color=c=0xfafafa:s=${W}x12000:d=1,format=rgb24" \
		-vf "drawtext=textfile=$TEXT:fontsize=28:fontcolor=0x1e1e1e:x=96:y=64:line_spacing=12,\
drawtext=textfile=$TEXT:fontsize=28:fontcolor=0x1e1e1e:x=2656:y=-4000:line_spacing=12,\
loop=loop=-1:size=1,fps=60,\
crop=${W}:${H}:0:'min(t*900\,12000-${H})',\
drawbox=x=0:y=0:w=${W}:h=64:color=0x2b2b2b:t=fill" \
		-t "$SECS" -c:v ffv1 -pix_fmt yuv420p "$SRC"
fi

enc() { # codec suffix filter bitrate outfile
	ffmpeg -hide_banner -loglevel error -y -vaapi_device "$DEV" -i "$SRC" \
		-vf "$3,format=nv12,hwupload" -c:v "$1" -bf 0 -g 600 -rc_mode CBR \
		-b:v "$4" -maxrate "$4" "$5"
}

for c in hevc h264 av1; do
	case $c in
		hevc) codec=hevc_vaapi ext=hevc ;;
		h264) codec=h264_vaapi ext=h264 ;;
		av1) codec=av1_vaapi ext=ivf ;;
	esac
	echo "encoding $c"
	# H.264 hardware encoders stop at 4096 px wide; that full-frame clip is skipped.
	enc "$codec" full "null" "$FBITRATE" "$OUT/full-$c.$ext" ||
		{ echo "  full-frame $c not supported by the encoder, skipped"; rm -f "$OUT/full-$c.$ext"; }
	q=0
	for y in 0 1440; do
		for x in 0 2560; do
			enc "$codec" "q$q" "crop=2560:1440:$x:$y" "$QBITRATE" "$OUT/q$q-$c.$ext"
			q=$((q + 1))
		done
	done
done
ls -l "$OUT"
