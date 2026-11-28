#!/usr/bin/env python3
"""tdm-send: stream a GNOME virtual monitor to the iMac receiver.

The screen-cast portal is asked for a *virtual* source; GNOME then exposes a
new monitor whose size follows the negotiated PipeWire format. The default,
3840x2160, is the highest mode the 2014/2015 iMac panel accepts under Linux;
its controller scales it to the 5K panel. The frame is split into 2x2
quadrants, each encoded with VA-API (H.264 by default, no B-frames, CBR) and
sent as its own RTP stream on UDP ports PORT..PORT+3; the receiver decodes the
four streams on four CPU cores. The heartbeat on PORT-1 carries the size,
rate and codec, so the receiver follows these settings.
"""

CODECS = {
    "h264": ("vah264enc", "h264parse", "rtph264pay"),
    "hevc": ("vah265enc", "h265parse", "rtph265pay"),
}

import argparse
import os
import signal
import socket
import subprocess
import sys

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gio, GLib, Gst  # noqa: E402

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
        self._load("module-null-sink", "sink_name=tdm_imac_speakers", "rate=48000",
                   "channels=2", "sink_properties='device.description=\"iMac speakers\"'")
        self._load("module-pipe-source", "source_name=tdm_imac_mic", f"file={self.fifo}",
                   "format=s16le", "rate=48000", "channels=2",
                   "source_properties='device.description=\"iMac microphone\"'")
        speakers = (
            "pulsesrc device=tdm_imac_speakers.monitor buffer-time=20000 latency-time=5000 ! "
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
        for p in self.pipelines:
            p.set_state(Gst.State.NULL)
        for m in reversed(self.modules):
            subprocess.run(["pactl", "unload-module", m], capture_output=True)
        self.pipelines.clear()
        self.modules.clear()


def build_pipeline(args, source):
    """Frames stay in GPU memory on the dmabuf path: videocrop only attaches a
    crop meta, and vapostproc crops, converts to NV12 and feeds the encoder."""
    w, h = args.width, args.height
    qw, qh = w // 2, h // 2
    feature = "" if args.shm or args.test else "(memory:DMABuf)"
    caps = f"video/x-raw{feature},width={w},height={h},framerate={args.fps}/1"
    enc, parse, pay = CODECS[args.codec]
    branches = []
    for i, (x, y) in enumerate([(0, 0), (qw, 0), (0, qh), (qw, qh)]):
        crop = f"videocrop left={x} right={w - x - qw} top={y} bottom={h - y - qh}"
        branches.append(
            f"t. ! queue max-size-buffers=1 leaky=downstream ! {crop} ! "
            f"vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! "
            f"{enc} rate-control=cbr bitrate={args.bitrate} b-frames=0 "
            f"key-int-max={args.gop} ref-frames=1 ! {parse} config-interval=-1 ! "
            f"{pay} config-interval=-1 mtu=1400 pt=96 ! "
            f"udpsink host={args.to} port={args.port + i} sync=false async=false")
    return f"{source} ! {caps} ! tee name=t " + " ".join(branches)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--to", required=True, help="receiver IP (iMac)")
    p.add_argument("--port", type=int, default=5000,
                   help="first video UDP port (4 used); the heartbeat goes to PORT-1")
    p.add_argument("--width", type=int, default=3840)
    p.add_argument("--height", type=int, default=2160)
    p.add_argument("--fps", type=int, default=60)
    p.add_argument("--codec", choices=sorted(CODECS), default="h264")
    p.add_argument("--bitrate", type=int, default=25000, help="kbit/s per quadrant")
    p.add_argument("--gop", type=int, default=120, help="frames between keyframes")
    p.add_argument("--test", action="store_true", help="test pattern instead of a virtual monitor")
    p.add_argument("--shm", action="store_true",
                   help="take frames in system memory instead of dmabuf (slower)")
    p.add_argument("--no-audio", action="store_true",
                   help="do not create the 'iMac speakers' / 'iMac microphone' devices")
    p.add_argument("--devices", action="store_true",
                   help="also attach the iMac's USB devices and disks (runs tdm-devices with sudo)")
    p.add_argument("--print", action="store_true", help="print the pipeline and exit")
    args = p.parse_args()

    Gst.init(None)
    portal = session = None
    if args.test:
        source = "videotestsrc is-live=true pattern=smpte"
    elif args.print:
        source = "pipewiresrc fd=FD path=NODE do-timestamp=true"
    else:
        portal = Portal()
        types = portal.available_source_types()
        if not types & SOURCE_VIRTUAL:
            sys.exit(f"this desktop's portal offers no virtual monitors (types={types})")
        session, node_id, fd = portal.open_virtual_monitor()
        source = (f"pipewiresrc fd={fd} path={node_id} do-timestamp=true "
                  f"keepalive-time=1000")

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
    GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGINT, loop.quit)
    GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGTERM, loop.quit)

    # The receiver shows its "No signal" slate until heartbeats arrive and
    # returns to it 1.5 s after they stop.
    hb = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    hb_payload = f"TDM1 {args.width}x{args.height}@{args.fps} {args.codec}".encode()

    def heartbeat():
        try:
            hb.sendto(hb_payload, (args.to, args.port - 1))
        except OSError:
            pass
        return True

    GLib.timeout_add(250, heartbeat)

    pipeline.set_state(Gst.State.PLAYING)
    print(f"streaming {args.width}x{args.height}@{args.fps} as 4 quadrants to "
          f"{args.to}:{args.port}-{args.port + 3}")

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

    try:
        loop.run()
    finally:
        if devices:
            devices.send_signal(signal.SIGINT)
            devices.wait()
        if audio:
            audio.stop()
        pipeline.set_state(Gst.State.NULL)
        if portal and session:
            portal.close(session)


if __name__ == "__main__":
    main()
