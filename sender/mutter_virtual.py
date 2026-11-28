"""A virtual monitor created through Mutter's own D-Bus API.

RemoteDesktop.CreateSession + ScreenCast.CreateSession (linked by the remote
desktop session id) + ScreenCast.Session.RecordVirtual with is-platform=true
makes GNOME treat the monitor as a real display: it redraws on every change,
including pointer movement, unlike the portal's screen-sharing virtual
monitor, which on GNOME 51 delivers a few frames per second at best. An
unsandboxed client on the session bus needs no permission dialog.

Mutter closes the sessions, and removes the monitor, when the D-Bus
connection that created them goes away; stop() ends them explicitly.
"""

from gi.repository import Gio, GLib

RD_BUS, RD_PATH = "org.gnome.Mutter.RemoteDesktop", "/org/gnome/Mutter/RemoteDesktop"
SC_BUS, SC_PATH = "org.gnome.Mutter.ScreenCast", "/org/gnome/Mutter/ScreenCast"
CURSOR_EMBEDDED = 1
CURSOR_METADATA = 2


def _mode(width, height, refresh):
    """One RecordVirtual mode: "size" is (uu); Mutter rejects (ii)."""
    return {
        "size": GLib.Variant("(uu)", (width, height)),
        "refresh-rate": GLib.Variant("d", refresh),
        "is-preferred": GLib.Variant("b", True),
    }


class MutterVirtualMonitor:
    def __init__(self, width, height, refresh=60.0, cursor_mode=CURSOR_EMBEDDED):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.rd_session = self._call(RD_BUS, RD_PATH, RD_BUS, "CreateSession", None)[0]
        session_id = self._call(
            RD_BUS, self.rd_session, "org.freedesktop.DBus.Properties", "Get",
            GLib.Variant("(ss)", (f"{RD_BUS}.Session", "SessionId")))[0]
        self.sc_session = self._call(
            SC_BUS, SC_PATH, SC_BUS, "CreateSession",
            GLib.Variant("(a{sv})", ({"remote-desktop-session-id": GLib.Variant("s", session_id)},)))[0]
        mode = _mode(width, height, refresh)
        props = {
            "cursor-mode": GLib.Variant("u", cursor_mode),
            "is-platform": GLib.Variant("b", True),
            "modes": GLib.Variant("aa{sv}", [mode]),
        }
        self.stream = self._call(SC_BUS, self.sc_session, f"{SC_BUS}.Session", "RecordVirtual",
                                 GLib.Variant("(a{sv})", (props,)))[0]

        self.node = None
        loop = GLib.MainLoop()

        def on_added(_conn, _sender, _path, _iface, _signal, params):
            self.node = params.unpack()[0]
            loop.quit()

        sub = self.bus.signal_subscribe(SC_BUS, f"{SC_BUS}.Stream", "PipeWireStreamAdded",
                                        self.stream, None, Gio.DBusSignalFlags.NONE, on_added)
        self._call(RD_BUS, self.rd_session, f"{RD_BUS}.Session", "Start", None)
        GLib.timeout_add_seconds(5, loop.quit)
        loop.run()
        self.bus.signal_unsubscribe(sub)
        if self.node is None:
            self.stop()
            raise RuntimeError("Mutter did not announce the virtual monitor's PipeWire stream")

    def _call(self, bus_name, path, iface, method, params):
        r = self.bus.call_sync(bus_name, path, iface, method, params, None,
                               Gio.DBusCallFlags.NONE, -1, None)
        return r.unpack() if r is not None else ()

    def stop(self):
        try:
            self._call(RD_BUS, self.rd_session, f"{RD_BUS}.Session", "Stop", None)
        except GLib.Error:
            pass
