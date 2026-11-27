#!/bin/sh
# Frame rate of each sender stage with test sources (no portal, no network).
# Usage: sender-bench.sh [seconds]
SECS="${1:-5}"
LOG="$(mktemp)"
trap 'rm -f "$LOG"' EXIT

measure() { # label pipeline
	timeout -s INT "$SECS" gst-launch-1.0 -e -v $2 ! \
		fpsdisplaysink video-sink=fakesink text-overlay=false sync=false >"$LOG" 2>&1
	printf '%-34s %s\n' "$1" "$(grep -o 'average: [0-9.]*' "$LOG" | tail -1)"
}

ENC="vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! vah265enc rate-control=cbr b-frames=0"
Q="video/x-raw,width=2560,height=1440,framerate=60/1"
F="video/x-raw,width=5120,height=2880,framerate=60/1"

measure "testsrc ball 1440p" "videotestsrc is-live=true pattern=ball ! $Q"
measure "testsrc smpte 1440p" "videotestsrc is-live=true pattern=smpte ! $Q"
measure "smpte 1440p + HEVC 30M" "videotestsrc is-live=true pattern=smpte ! $Q ! $ENC bitrate=30000"
measure "smpte 5K + HEVC 120M" "videotestsrc is-live=true pattern=smpte ! $F ! $ENC bitrate=120000"
measure "smpte 5K + crop + HEVC 30M" "videotestsrc is-live=true pattern=smpte ! $F ! videocrop right=2560 bottom=1440 ! $ENC bitrate=30000"
