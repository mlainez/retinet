#!/bin/sh
# Prototype receiver: four RTP/HEVC quadrant streams decoded on the CPU and
# composed into one WxH frame. Stand-in for the C video path; tdm starts it
# when a sender's heartbeat arrives.
#   iMac:          rx-gst                  (kmssink, one panel tile only)
#   any desktop:   SINK=autovideosink SCALE=1280x720 rx-gst
#   small test:    W=1280 H=800 rx-gst     (matches tdm-send --width/--height)
PORT="${PORT:-5000}"
W="${W:-5120}"
H="${H:-2880}"
DRM_DRIVER="$(basename "$(readlink /sys/class/drm/card0/device/driver 2>/dev/null)")"
SINK="${SINK:-kmssink driver-name=${DRM_DRIVER:-amdgpu} sync=false}"
SCALE="${SCALE:-}"
LATENCY="${LATENCY:-20}"
QW=$((W / 2))
QH=$((H / 2))

caps='application/x-rtp,media=video,clock-rate=90000,encoding-name=H265,payload=96'
out="compositor name=mix background=black \
	sink_0::xpos=0 sink_0::ypos=0 sink_1::xpos=$QW sink_1::ypos=0 \
	sink_2::xpos=0 sink_2::ypos=$QH sink_3::xpos=$QW sink_3::ypos=$QH ! \
	video/x-raw,width=$W,height=$H"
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
