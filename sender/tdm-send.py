#!/usr/bin/env python3
"""tdm-send: stream a GNOME virtual monitor to the iMac receiver.

Mutter's D-Bus API creates a virtual monitor (3840x2160 by default, the
highest mode the 2014/2015 iMac panel accepts under Linux; its controller
scales it to the 5K panel). It is encoded as one low-delay H.264 stream,
either 4:4:4 by x264 on the CPU or zero-copy on the GPU (tdm-zerocopy), and
sent as RTP on UDP PORT. A heartbeat on PORT-1 carries the size, rate and
codec. "iMac speakers" and "iMac microphone" audio devices are added while
streaming.

With --to auto (the default) the sender waits for the iMac's beacon and
exits with status 3 when it has not been heard for BEACON_LOST seconds.
"""

CODECS = {
    "h264": ("vah264enc", "h264parse", "rtph264pay"),
    "hevc": ("vah265enc", "h265parse", "rtph265pay"),
}

import argparse
import fcntl
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time
from collections import deque

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GstVideo", "1.0")
from gi.repository import Gio, GLib, Gst, GstVideo  # noqa: E402

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gnome_layout  # noqa: E402
import discovery  # noqa: E402
import gpus  # noqa: E402
import mutter_virtual  # noqa: E402

BEACON_LOST = 10
EXIT_IMAC_GONE = 3

PORTAL_BUS = "org.freedesktop.portal.Desktop"
PORTAL_PATH = "/org/freedesktop/portal/desktop"
SCREENCAST_IFACE = "org.freedesktop.portal.ScreenCast"
SOURCE_VIRTUAL = 4
CURSOR_EMBEDDED = 2
PERSIST_UNTIL_REVOKED = 2
TOKEN_FILE = os.path.join(GLib.get_user_config_dir(), "tdm-send", "restore-token")


class Portal:
    """Minimal synchronous wrapper around the ScreenCast portal."""

    def __init__(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.sender = self.bus.get_unique_name()[1:].replace(".", "_")
        self.counter = 0

    def _token(self):
        self.counter += 1
        return f"tdm{os.getpid()}_{self.counter}"

    def available_source_types(self):
        v = self.bus.call_sync(
            PORTAL_BUS, PORTAL_PATH, "org.freedesktop.DBus.Properties", "Get",
            GLib.Variant("(ss)", (SCREENCAST_IFACE, "AvailableSourceTypes")),
            GLib.VariantType("(v)"), Gio.DBusCallFlags.NONE, -1, None)
        return v.unpack()[0]

    def _request(self, method, params_fn):
        """Call a portal method that answers through a Request object."""
        token = self._token()
        path = f"/org/freedesktop/portal/desktop/request/{self.sender}/{token}"
        loop = GLib.MainLoop()
        result = {}

        def on_response(_conn, _sender, _path, _iface, _signal, params):
            code, results = params.unpack()
            result["code"] = code
            result["results"] = results
            loop.quit()

        sub = self.bus.signal_subscribe(
            PORTAL_BUS, "org.freedesktop.portal.Request", "Response", path,
            None, Gio.DBusSignalFlags.NO_MATCH_RULE, on_response)
        self.bus.call_sync(PORTAL_BUS, PORTAL_PATH, SCREENCAST_IFACE, method,
                           params_fn(token), None, Gio.DBusCallFlags.NONE, -1, None)
        loop.run()
        self.bus.signal_unsubscribe(sub)
        if result["code"] != 0:
            raise RuntimeError(f"portal {method} refused (code {result['code']})")
        return result["results"]

    def open_virtual_monitor(self):
        res = self._request("CreateSession", lambda t: GLib.Variant(
            "(a{sv})", ({"handle_token": GLib.Variant("s", t),
                         "session_handle_token": GLib.Variant("s", t)},)))
        session = res["session_handle"]

        opts = {
            "handle_token": None,
            "types": GLib.Variant("u", SOURCE_VIRTUAL),
            "multiple": GLib.Variant("b", False),
            "cursor_mode": GLib.Variant("u", CURSOR_EMBEDDED),
            "persist_mode": GLib.Variant("u", PERSIST_UNTIL_REVOKED),
        }
        restore = _read_token()
        if restore:
            opts["restore_token"] = GLib.Variant("s", restore)

        def select_params(t):
            opts["handle_token"] = GLib.Variant("s", t)
            return GLib.Variant("(oa{sv})", (session, opts))

        self._request("SelectSources", select_params)
        res = self._request("Start", lambda t: GLib.Variant(
            "(osa{sv})", (session, "", {"handle_token": GLib.Variant("s", t)})))
        if "restore_token" in res:
            _write_token(res["restore_token"])
        node_id = res["streams"][0][0]

        fd_list_out = self.bus.call_with_unix_fd_list_sync(
            PORTAL_BUS, PORTAL_PATH, SCREENCAST_IFACE, "OpenPipeWireRemote",
            GLib.Variant("(oa{sv})", (session, {})), GLib.VariantType("(h)"),
            Gio.DBusCallFlags.NONE, -1, None, None)
        reply, fds = fd_list_out
        fd = fds.get(reply.unpack()[0])
        return session, node_id, fd

    def close(self, session):
        self.bus.call_sync(PORTAL_BUS, session, "org.freedesktop.portal.Session",
                           "Close", None, None, Gio.DBusCallFlags.NONE, -1, None)


def _read_token():
    try:
        with open(TOKEN_FILE) as f:
            return f.read().strip() or None
    except OSError:
        return None


def _write_token(token):
    os.makedirs(os.path.dirname(TOKEN_FILE), exist_ok=True)
    with open(TOKEN_FILE, "w") as f:
        f.write(token)


AUDIO_CAPS = ("application/x-rtp,media=audio,clock-rate=48000,encoding-name=L16,"
              "channels=2,payload=96")


class AudioBridge:
    """'iMac speakers' and 'iMac microphone' devices in this desktop session.

    A PulseAudio-API null sink is captured and sent to the iMac as RTP L16
    (UDP PORT+10); RTP from the iMac's microphone (UDP PORT+11) feeds a pipe
    source. Both devices disappear when the bridge stops."""

    def __init__(self, to, port):
        self.to, self.port = to, port
        self.modules, self.pipelines = [], []
        self.fifo = os.path.join(GLib.get_user_runtime_dir(), "tdm-imac-mic")

    def _load(self, *args):
        r = subprocess.run(["pactl", "load-module", *args], capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(f"pactl load-module {args[0]}: {r.stderr.strip()}")
        self.modules.append(r.stdout.strip())

    def start(self):
        # Devices left behind by a sender that was killed.
        r = subprocess.run(["pactl", "list", "short", "modules"], capture_output=True, text=True)
        for line in r.stdout.splitlines():
            if "tdm_imac_" in line:
                subprocess.run(["pactl", "unload-module", line.split()[0]], capture_output=True)
        self._load("module-null-sink", "sink_name=tdm_imac_speakers", "rate=48000",
                   "channels=2", "sink_properties='device.description=\"iMac speakers\"'")
        self._load("module-pipe-source", "source_name=tdm_imac_mic", f"file={self.fifo}",
                   "format=s16le", "rate=48000", "channels=2",
                   "source_properties='device.description=\"iMac microphone\"'")
        # Pinned to the iMac sink's monitor. A pulsesrc on "<sink>.monitor"
        # started while that sink is the default follows the default sink,
        # and would keep sending whatever plays on the newly chosen output.
        speakers = (
            "pipewiresrc target-object=tdm_imac_speakers "
            "stream-properties=\"props,stream.capture.sink=true,node.dont-reconnect=true,"
            "node.latency=240/48000,node.name=tdm_imac_speakers_capture\" ! "
            "audio/x-raw,rate=48000,channels=2 ! "
            "audioconvert ! audioresample ! audio/x-raw,format=S16BE,rate=48000,channels=2 ! "
            f"rtpL16pay pt=96 mtu=1400 ! udpsink host={self.to} port={self.port + 10} "
            "sync=false async=false")
        mic = (
            f"udpsrc port={self.port + 11} caps=\"{AUDIO_CAPS}\" ! rtpjitterbuffer latency=40 ! "
            "rtpL16depay ! audioconvert ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! "
            f"filesink location={self.fifo} sync=false buffer-mode=unbuffered")
        for desc in (speakers, mic):
            p = Gst.parse_launch(desc)
            p.set_state(Gst.State.PLAYING)
            self.pipelines.append(p)

    def stop(self):
        # Modules first: unloading the pipe source closes the FIFO's reader,
        # which unblocks a filesink write; stopping the mic pipeline first
        # would wait forever on that write.
        for m in reversed(self.modules):
            subprocess.run(["pactl", "unload-module", m], capture_output=True)
        for p in self.pipelines:
            p.set_state(Gst.State.NULL)
        self.pipelines.clear()
        self.modules.clear()


class Repeater:
    """Feeds the encoder from GNOME's frames.

    A new frame is pushed the moment GNOME delivers it (appsink new-sample,
    in the capture thread). When the screen is idle, a timer repeats the last
    frame every IDLE_REPEAT seconds so the receiver keeps receiving and can
    recover a lost picture."""

    def __init__(self, pipeline, fps):
        self.capture = pipeline.get_by_name("capture")
        self.feed = pipeline.get_by_name("feed")
        self.fps = fps
        self.period = 1.0 / fps
        self.last = None
        self.last_push = 0.0
        self.caps_set = False
        self.frames = 0
        self.lock = threading.Lock()

    def start(self):
        self.capture.set_property("emit-signals", True)
        self.capture.connect("new-sample", self.on_sample)
        GLib.timeout_add(max(1, int(500 / self.fps)), self.tick)

    def on_sample(self, sink):
        sample = sink.emit("pull-sample")
        if sample is None:
            return Gst.FlowReturn.OK
        with self.lock:
            if not self.caps_set:
                s = sample.get_caps().get_structure(0)
                self.feed.set_property("caps", Gst.Caps.from_string(
                    f"video/x-raw,format={s.get_string('format')},"
                    f"width={s.get_value('width')},height={s.get_value('height')},"
                    f"framerate={self.fps}/1"))
                self.caps_set = True
            self.last = sample.get_buffer()
            self._push()
        return Gst.FlowReturn.OK

    IDLE_REPEAT = 0.1

    def tick(self):
        # Repeats only fill idle gaps: while GNOME delivers frames, a repeat
        # would push the encoder past the frame rate and delay the next real
        # frame behind it.
        with self.lock:
            if self.last is not None and time.monotonic() - self.last_push >= self.IDLE_REPEAT:
                self._push()
        return True

    def _push(self):
        # A shallow copy: new timestamps, same memory.
        buf = self.last.copy()
        buf.pts = buf.dts = Gst.CLOCK_TIME_NONE
        buf.duration = Gst.SECOND // self.fps
        self.feed.emit("push-buffer", buf)
        self.last_push = time.monotonic()
        self.frames += 1


class KeyframeRequests:
    """Forces a keyframe when the receiver asks for one ("TDM-KEY" on UDP
    PORT-2): when its decoder starts or has lost the picture."""

    def __init__(self, pipeline, port):
        self.enc = pipeline.get_by_name("enc")
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("0.0.0.0", port))
        self.sock.setblocking(False)
        self.last = 0.0
        self.count = 0
        GLib.io_add_watch(self.sock.fileno(), GLib.IO_IN, self.on_request)

    def on_request(self, *_):
        try:
            while True:
                data, _ = self.sock.recvfrom(64)
                if not data.startswith(b"TDM-KEY"):
                    continue
                now = time.monotonic()
                if now - self.last < 0.25 or not self.enc:
                    continue
                self.last = now
                self.count += 1
                event = GstVideo.video_event_new_upstream_force_key_unit(
                    Gst.CLOCK_TIME_NONE, True, self.count)
                self.enc.get_static_pad("src").send_event(event)
        except BlockingIOError:
            pass
        return True


def build_pipeline(args, source):
    """Each branch crops its quadrant from the system-memory frame (GNOME's
    virtual monitor does not negotiate dmabuf here) and vapostproc uploads it
    and converts it to NV12 on the GPU for the encoder.

    identity drop-allocation=true makes videocrop copy the quadrant instead
    of attaching a crop meta: GStreamer 1.28's vapostproc applies that meta
    wrongly (wrong region and colours)."""
    w, h = args.width, args.height
    qw, qh = w // 2, h // 2
    if args.test:
        caps = f"video/x-raw,format=BGRx,width={w},height={h},framerate={args.fps}/1"
    else:
        # GNOME delivers frames only when the screen changes (about 1 fps on
        # an idle desktop, plus empty cursor-only buffers). The capture branch
        # keeps only the latest frame; a timer (Repeater) pushes it into the
        # appsrc at a constant rate, so the encoders get regular timestamps
        # and a keyframe every --gop frames whatever the screen does. The
        # requested size makes GNOME create the virtual monitor at that size.
        capture = (f"{source} ! video/x-raw,width={w},height={h} ! "
                   f"appsink name=capture max-buffers=1 drop=true sync=false")
        source = (f"{capture} appsrc name=feed is-live=true format=time do-timestamp=true "
                  f"max-buffers=2 leaky-type=downstream")
        caps = "queue max-size-buffers=1 leaky=downstream"
    enc, parse, pay = CODECS[args.codec]

    def rate(streams):
        # Constant quality unless a bitrate is asked for: a static desktop
        # costs almost nothing and motion takes what it needs.
        if args.bitrate:
            return f"rate-control=cbr bitrate={args.bitrate // streams}"
        return f"rate-control=cqp qpi={args.qp} qpp={args.qp}"

    out = (f"{parse} name=vparse config-interval=-1 ! {pay} config-interval=-1 mtu=1400 pt=96 ! "
           f"udpsink host={args.to} port={args.port} sync=false async=false")
    if args.tiles == 1 and args.encoder == "x264":
        # x264 on the CPU straight from the system-memory frame, as opendisplay
        # does: no 33 MB upload per 4K frame to the GPU, and sliced threads keep
        # the encoder's own delay to one frame. Keyframes come on request
        # (KeyframeRequests) rather than periodically: both a periodic
        # keyframe and an intra-refresh sweep are visible on a desktop.
        # 4:4:4 keeps full colour resolution for text.
        # In pass=qual, x264enc still applies "bitrate" as the VBV maximum
        # (default 2048 kbit/s): motion was squeezed into a few Mbit/s and
        # the picture dipped whenever the VBV buffer ran dry. 500 Mbit/s with
        # a quarter-second buffer never binds on a desktop.
        quality = (f"pass=cbr bitrate={args.bitrate}" if args.bitrate
                   else f"pass=qual quantizer={args.qp} bitrate=500000 vbv-buf-capacity=250")
        chroma = "Y444" if args.chroma == "444" else "I420"
        return (f"{source} ! {caps} ! videoconvert name=conv n-threads=8 ! video/x-raw,format={chroma} ! "
                f"x264enc name=enc speed-preset={args.preset} tune=zerolatency bframes=0 "
                f"sliced-threads=true threads=16 key-int-max={args.gop} {quality} ! {out}")
    if args.tiles == 1:
        # One full-frame stream: one encoder, one decoder, no reassembly.
        return (f"{source} ! {caps} ! queue max-size-buffers=1 leaky=downstream ! "
                f"identity drop-allocation=true ! "
                f"vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! "
                f"{enc} {rate(1)} b-frames=0 num-slices=8 "
                f"key-int-max={args.gop} ref-frames=1 ! {out}")
    branches = []
    for i, (x, y) in enumerate([(0, 0), (qw, 0), (0, qh), (qw, qh)]):
        crop = f"videocrop left={x} right={w - x - qw} top={y} bottom={h - y - qh}"
        branches.append(
            f"t. ! queue max-size-buffers=1 leaky=downstream ! {crop} ! identity drop-allocation=true ! "
            f"vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! "
            f"{enc} {rate(4)} b-frames=0 num-slices=4 "
            f"key-int-max={args.gop} ref-frames=1 ! {parse} name=vparse{i} config-interval=-1 ! "
            f"{pay} config-interval=-1 mtu=1400 pt=96 ! "
            f"udpsink host={args.to} port={args.port + i} sync=false async=false")
    return f"{source} ! {caps} ! tee name=t " + " ".join(branches)


def pick_encoder(args, helper):
    """vaapi when tdm-zerocopy finds a GPU that encodes args.codec, else x264.
    Sets args.device to the chosen render node."""
    if args.capture != "mutter" or args.tiles != 1 or args.test or args.print:
        return "x264"
    if not os.access(helper, os.X_OK):
        print(f"encoder: x264 ({helper} is not built)", file=sys.stderr)
        return "x264"
    r = subprocess.run([helper, "--probe", "--codec", args.codec, "--device", args.device],
                       capture_output=True, text=True)
    if r.returncode != 0:
        reason = (r.stderr.strip().splitlines() or ["no GPU encoder"])[-1]
        print(f"encoder: x264 ({reason})", file=sys.stderr)
        return "x264"
    args.device = r.stdout.strip()
    print(f"encoder: GPU zero-copy on {args.device}", file=sys.stderr)
    return "vaapi"


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--to", default="auto",
                   help="receiver IP, or auto: the first iMac that announces itself (default)")
    p.add_argument("--port", type=int, default=5000,
                   help="first video UDP port (4 used); the heartbeat goes to PORT-1")
    p.add_argument("--width", type=int, default=3840)
    p.add_argument("--height", type=int, default=2160)
    p.add_argument("--fps", type=int, default=60)
    p.add_argument("--codec", choices=sorted(CODECS), default="h264")
    p.add_argument("--encoder", choices=("auto", "x264", "vaapi", "va"), default="auto",
                   help="auto: vaapi if a GPU can encode, else x264 (default); "
                        "x264: 4:4:4 on the CPU, sharpest text; "
                        "vaapi: zero-copy on the GPU (tdm-zerocopy), almost no CPU, 4:2:0; "
                        "va: GStreamer VA-API through system memory")
    p.add_argument("--device", default="auto",
                   help="render node for --encoder vaapi, e.g. /dev/dri/renderD129 "
                        "(default: a GPU that can encode, preferring the one with screens)")
    p.add_argument("--preset", default="ultrafast",
                   help="x264 speed preset: ultrafast keeps 4K 4:4:4 under one frame time "
                        "(10-12 ms on a Ryzen 7 7800X3D; superfast took 16-19 ms)")
    p.add_argument("--chroma", choices=("444", "420"), default="444",
                   help="x264 colour resolution: 444 keeps text sharp (default)")
    p.add_argument("--capture", choices=("mutter", "portal"), default="mutter",
                   help="virtual monitor from Mutter's D-Bus API (GNOME, no dialog) "
                        "or the xdg screen-cast portal")
    p.add_argument("--tiles", type=int, choices=(1, 4), default=1,
                   help="1: one full-frame stream (default); 4: quadrant streams")
    p.add_argument("--stats", action="store_true", help="print frame rates every 5 s")
    p.add_argument("--scale", type=float, default=1.5,
                   help="GNOME scale of the iMac monitor (1.5: looks like 2560x1440)")
    p.add_argument("--qp", type=int, default=14,
                   help="constant quality (lower is sharper and larger), used without --bitrate")
    p.add_argument("--bitrate", type=int, default=0,
                   help="constant bitrate in kbit/s for the whole frame (default: constant quality)")
    p.add_argument("--gop", type=int, default=0,
                   help="frames between periodic keyframes (default: 20 s with x264, which "
                        "sends keyframes on the receiver's request; one second otherwise)")
    p.add_argument("--test", action="store_true", help="test pattern instead of a virtual monitor")
    p.add_argument("--no-audio", action="store_true",
                   help="do not create the 'iMac speakers' / 'iMac microphone' devices")
    p.add_argument("--devices", action="store_true",
                   help="also attach the iMac's USB devices and disks (runs tdm-devices with sudo)")
    p.add_argument("--print", action="store_true", help="print the pipeline and exit")
    p.add_argument("--list-gpus", action="store_true",
                   help="print the GPUs and whether they can encode, as JSON, and exit")
    args = p.parse_args()
    helper = os.path.join(os.path.dirname(os.path.abspath(__file__)), "zerocopy", "tdm-zerocopy")
    if args.list_gpus:
        print(json.dumps(gpus.list_gpus(helper, args.codec) if os.access(helper, os.X_OK) else []))
        return
    if args.encoder == "auto":
        args.encoder = pick_encoder(args, helper)
    zerocopy = args.encoder == "vaapi"
    if zerocopy and (args.capture != "mutter" or args.tiles != 1 or args.test or args.print):
        sys.exit("--encoder vaapi needs --capture mutter, one stream, and no --test/--print")
    if zerocopy and not os.access(helper, os.X_OK):
        sys.exit(f"{helper} is missing: build it with `make -C sender/zerocopy`")
    on_request = args.encoder == "x264" and args.tiles == 1 and not args.test
    args.gop = args.gop or (args.fps * 20 if on_request else args.fps)

    # Two senders would interleave their streams on the same receiver ports.
    lock = open(os.path.join(GLib.get_user_runtime_dir(), "tdm-send.lock"), "w")
    try:
        if not args.print:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit("tdm-send is already running")

    beacon = None
    if not args.print:
        try:
            beacon = discovery.Beacon()
        except OSError as e:
            if args.to == "auto":
                sys.exit(f"cannot listen for the iMac's beacon: {e}")
    if args.to == "auto":
        discovery.write_status("searching")
        print("waiting for an iMac to announce itself...", flush=True)
        args.to = beacon.wait()
        print(f"found the iMac at {args.to}", flush=True)

    Gst.init(None)
    portal = session = monitor = None
    if args.test:
        source = "videotestsrc is-live=true pattern=smpte"
    elif args.print:
        source = "pipewiresrc fd=FD path=NODE do-timestamp=true"
    elif args.capture == "mutter":
        # With the zero-copy encoder the pointer travels separately (Mutter
        # cursor metadata -> UDP -> the iMac's hardware cursor plane) instead
        # of being drawn into every encoded frame.
        cursor = mutter_virtual.CURSOR_METADATA if zerocopy else mutter_virtual.CURSOR_EMBEDDED
        monitor = mutter_virtual.MutterVirtualMonitor(args.width, args.height, float(args.fps),
                                                      cursor)
        source = f"pipewiresrc path={monitor.node} do-timestamp=true always-copy=true"
    else:
        portal = Portal()
        types = portal.available_source_types()
        if not types & SOURCE_VIRTUAL:
            sys.exit(f"this desktop's portal offers no virtual monitors (types={types})")
        session, node_id, fd = portal.open_virtual_monitor()
        # always-copy returns each buffer to GNOME at once; holding them in the
        # tee/queue/videorate chain starves GNOME of free buffers and the
        # virtual monitor stops producing frames after the first one.
        source = (f"pipewiresrc fd={fd} path={node_id} do-timestamp=true "
                  f"always-copy=true keepalive-time=16")

    if zerocopy:
        # Video is captured, encoded and sent by tdm-zerocopy; this process
        # keeps the virtual monitor, layout, heartbeat, audio and devices.
        pipeline = Gst.Pipeline()
    else:
        desc = build_pipeline(args, source)
        if args.print:
            print(desc)
            return
        pipeline = Gst.parse_launch(desc)
    loop = GLib.MainLoop()

    def on_message(_bus, msg):
        if msg.type == Gst.MessageType.ERROR:
            err, dbg = msg.parse_error()
            print(f"error: {err.message}\n{dbg}", file=sys.stderr)
            loop.quit()
        elif msg.type == Gst.MessageType.EOS:
            loop.quit()

    bus = pipeline.get_bus()
    bus.add_signal_watch()
    bus.connect("message", on_message)
    # Python runs signal handlers only when the interpreter gets control back;
    # the timer hands it control while the GLib loop waits.
    signal.signal(signal.SIGINT, lambda *_: loop.quit())
    signal.signal(signal.SIGTERM, lambda *_: loop.quit())
    GLib.timeout_add(200, lambda: True)

    # The receiver shows its "No signal" slate until heartbeats arrive and
    # returns to it 1.5 s after they stop.
    hb = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    hb_payload = f"TDM1 {args.width}x{args.height}@{args.fps} {args.codec} {args.tiles}".encode()

    def heartbeat():
        try:
            hb.sendto(hb_payload, (args.to, args.port - 1))
        except OSError:
            pass
        return True

    GLib.timeout_add(250, heartbeat)

    gone = [False]

    def check_beacon():
        beacon.drain()
        age = beacon.age(args.to)
        if age is not None and age > BEACON_LOST:
            print(f"the iMac at {args.to} has not been heard for {age:.0f} s", file=sys.stderr)
            gone[0] = True
            loop.quit()
            return False
        return True

    if beacon:
        GLib.timeout_add(1000, check_beacon)

    pipeline.set_state(Gst.State.PLAYING)
    layout = "one stream" if args.tiles == 1 else "4 quadrants"
    print(f"streaming {args.width}x{args.height}@{args.fps} {args.codec} as {layout} "
          f"to {args.to}:{args.port}")

    keyframes = KeyframeRequests(pipeline, args.port - 2) if on_request else None  # noqa: F841
    encoder_proc = None
    if zerocopy:
        cmd = [helper, "--node", str(monitor.node), "--to", args.to, "--port", str(args.port),
               "--key-port", str(args.port - 2), "--fps", str(args.fps), "--qp", str(args.qp),
               "--codec", args.codec, "--size", f"{args.width}x{args.height}",
               "--device", args.device]
        if args.stats:
            cmd.append("--stats")
        encoder_proc = subprocess.Popen(cmd)

        def on_helper_exit(_pid, status):
            print(f"tdm-zerocopy exited ({status})", file=sys.stderr)
            loop.quit()

        GLib.child_watch_add(GLib.PRIORITY_DEFAULT, encoder_proc.pid, on_helper_exit)
    repeater = None
    if not args.test and not zerocopy:
        repeater = Repeater(pipeline, args.fps)
        repeater.start()

    if args.stats and repeater:
        captured = [0]

        def on_capture(_pad, _info):
            captured[0] += 1
            return Gst.PadProbeReturn.OK

        repeater.capture.get_static_pad("sink").add_probe(Gst.PadProbeType.BUFFER, on_capture)
        last = [0]

        # Conversion + encoder throughput and latency. Without B-frames the
        # encoder keeps frame order, so frames entering the conversion stage
        # (after the leaky queue's drops) are matched in order with frames
        # leaving the parser.
        pushed, encoded, delays = deque(), [0], []

        def on_feed(_pad, _info):
            pushed.append(time.monotonic())
            return Gst.PadProbeReturn.OK

        def on_encoded(_pad, _info):
            encoded[0] += 1
            if pushed:
                delays.append(time.monotonic() - pushed.popleft())
            return Gst.PadProbeReturn.OK

        conv = pipeline.get_by_name("conv")
        (conv.get_static_pad("sink") if conv else repeater.feed.get_static_pad("src")).add_probe(
            Gst.PadProbeType.BUFFER, on_feed)
        parser = pipeline.get_by_name("vparse") or pipeline.get_by_name("vparse0")
        parser.get_static_pad("src").add_probe(Gst.PadProbeType.BUFFER, on_encoded)

        def report():
            sent = repeater.frames - last[0]
            last[0] = repeater.frames
            lat = f"{1000 * sum(delays) / len(delays):5.1f} ms" if delays else "  n/a"
            print(f"stats: {captured[0] / 5:5.1f} fps from GNOME, "
                  f"{sent / 5:5.1f} fps to the encoder, {encoded[0] / 5:5.1f} fps encoded, "
                  f"convert+encode latency {lat}", flush=True)
            captured[0] = encoded[0] = 0
            delays.clear()
            return True

        GLib.timeout_add(5000, report)

    # GNOME does not add the virtual monitor to the desktop layout by itself.
    if not args.test:
        tries = [0]

        def place_monitor():
            tries[0] += 1
            try:
                connector = gnome_layout.extend(scale=args.scale)
            except GLib.Error as e:
                connector = None
                if tries[0] >= 10:
                    print(f"could not add the iMac to the desktop layout: {e.message}",
                          file=sys.stderr)
            if connector:
                print(f"iMac monitor {connector} placed right of the other monitors "
                      f"at {args.scale:g}x scale")
                return False
            return tries[0] < 10

        GLib.timeout_add(1000, place_monitor)

    audio = None
    if not args.no_audio:
        audio = AudioBridge(args.to, args.port)
        try:
            audio.start()
            print("audio: 'iMac speakers' and 'iMac microphone' added")
        except (RuntimeError, GLib.Error) as e:
            print(f"audio disabled: {e}", file=sys.stderr)
            audio.stop()
            audio = None

    devices = None
    if args.devices:
        helper = os.path.join(os.path.dirname(os.path.abspath(__file__)), "tdm-devices.py")
        devices = subprocess.Popen(["sudo", sys.executable, helper, "--to", args.to])

    if not args.print:
        discovery.write_status("streaming", imac=args.to, encoder=args.encoder,
                               device=os.path.realpath(args.device) if zerocopy else None)
    try:
        loop.run()
    finally:
        discovery.write_status("stopped")
        if encoder_proc and encoder_proc.poll() is None:
            encoder_proc.terminate()
            try:
                encoder_proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                encoder_proc.kill()
        if devices:
            devices.send_signal(signal.SIGINT)
            devices.wait()
        if audio:
            audio.stop()
        pipeline.set_state(Gst.State.NULL)
        if portal and session:
            portal.close(session)
        if monitor:
            monitor.stop()
    if gone[0]:
        sys.exit(EXIT_IMAC_GONE)


if __name__ == "__main__":
    main()
