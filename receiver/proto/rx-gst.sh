#!/bin/sh
# Prototype receiver (H.264 or HEVC over RTP). Stand-in for the C video path;
# tdm starts it when a sender's heartbeat arrives and sets W, H, CODEC and
# TILES from it.
#   TILES=1 (default): one full-frame stream on PORT, one multi-threaded
#                      decoder, straight to the display.
#   TILES=4:           four quadrant streams on PORT..PORT+3, one decoder
#                      thread each, reassembled by compositor.
#   any desktop:   SINK=autovideosink SCALE=1280x720 rx-gst
#   small test:    W=1280 H=800 rx-gst     (matches tdm-send --width/--height)
PORT="${PORT:-5000}"
W="${W:-3840}"
H="${H:-2160}"
CODEC="${CODEC:-h264}"
TILES="${TILES:-1}"
case $CODEC in
	hevc) ENC=H265 DEPAY=rtph265depay PARSE=h265parse DEC=avdec_h265 ;;
	*) ENC=H264 DEPAY=rtph264depay PARSE=h264parse DEC=avdec_h264 ;;
esac
DRM_DRIVER="$(basename "$(readlink /sys/class/drm/card0/device/driver 2>/dev/null)")"
# tdm leaves its slate on the CRTC; without a fresh modeset amdgpu rejects
# kmssink's page flips onto a framebuffer of a different layout.
SINK="${SINK:-kmssink driver-name=${DRM_DRIVER:-amdgpu} force-modesetting=true sync=false}"
SCALE="${SCALE:-}"
LATENCY="${LATENCY:-20}"
QW=$((W / 2))
QH=$((H / 2))

caps="application/x-rtp,media=video,clock-rate=90000,encoding-name=$ENC,payload=96"
# mode=none times frames by their arrival: a display shows them as soon as
# they come; sender-clock timestamps would make late bursts (e.g. after an
# idle screen) arrive "too late" and get dropped.
rtp="rtpjitterbuffer mode=none latency=$LATENCY ! $DEPAY ! $PARSE"

tail=""
if [ -n "$SCALE" ]; then
	tail="videoscale ! video/x-raw,width=${SCALE%x*},height=${SCALE#*x} ! "
fi
tail="${tail}videoconvert n-threads=${CONVERT_THREADS:-2} ! video/x-raw,format=BGRx ! $SINK"

if [ "$TILES" = 1 ]; then
	eval exec gst-launch-1.0 -e "$@" udpsrc port=$PORT buffer-size=16777216 caps=\"$caps\" ! \
		$rtp ! queue max-size-buffers=8 ! $DEC max-threads=4 thread-type=slice ! queue max-size-buffers=2 leaky=downstream ! $tail
fi

# The output is pinned to the decoders' I420 at 60 fps: unpinned, compositor
# picks 25 fps and a 16-bit-per-channel format that is far too slow on a CPU.
out="compositor name=mix background=black \
	sink_0::xpos=0 sink_0::ypos=0 sink_1::xpos=$QW sink_1::ypos=0 \
	sink_2::xpos=0 sink_2::ypos=$QH sink_3::xpos=$QW sink_3::ypos=$QH ! \
	video/x-raw,format=I420,width=$W,height=$H,framerate=${FPS:-60}/1 ! $tail"
src=""
for i in 0 1 2 3; do
	src="$src udpsrc port=$((PORT + i)) caps=\"$caps\" ! $rtp ! \
		$DEC max-threads=1 ! queue max-size-buffers=2 leaky=downstream ! mix.sink_$i"
done
eval exec gst-launch-1.0 -e "$@" $out $src
