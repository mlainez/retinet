#!/bin/sh
# Prototype receiver: four RTP/HEVC quadrant streams decoded on the CPU and
# composed into one 5120x2880 frame. Stand-in for the C receiver while the
# panel and decode numbers are measured.
#   iMac debug image:  rx-gst.sh               (kmssink, one panel tile only)
#   any desktop:       SINK=autovideosink SCALE=1280x720 rx-gst.sh
PORT="${PORT:-5000}"
SINK="${SINK:-kmssink driver-name=amdgpu sync=false}"
SCALE="${SCALE:-}"
LATENCY="${LATENCY:-20}"

caps='application/x-rtp,media=video,clock-rate=90000,encoding-name=H265,payload=96'
out="compositor name=mix background=black \
	sink_0::xpos=0 sink_0::ypos=0 sink_1::xpos=2560 sink_1::ypos=0 \
	sink_2::xpos=0 sink_2::ypos=1440 sink_3::xpos=2560 sink_3::ypos=1440 ! \
	video/x-raw,width=5120,height=2880"
if [ -n "$SCALE" ]; then
	out="$out ! videoscale ! video/x-raw,width=${SCALE%x*},height=${SCALE#*x}"
fi
out="$out ! videoconvert ! $SINK"

src=""
for i in 0 1 2 3; do
	src="$src udpsrc port=$((PORT + i)) caps=\"$caps\" ! \
		rtpjitterbuffer latency=$LATENCY ! rtph265depay ! h265parse ! \
		avdec_h265 max-threads=1 ! queue max-size-buffers=2 leaky=downstream ! mix.sink_$i"
done

eval exec gst-launch-1.0 -e "$@" $out $src
