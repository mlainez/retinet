"""Places GNOME's virtual screen-cast monitor next to the existing monitors.

GNOME creates the portal's virtual monitor without adding it to the desktop
layout, so the pointer and windows cannot reach it. extend() applies a
temporary layout (Mutter DisplayConfig, method 1) that keeps every active
monitor where it is and adds the virtual monitor to the right of them, top
edges aligned.
"""

from gi.repository import Gio, GLib

BUS = "org.gnome.Mutter.DisplayConfig"
PATH = "/org/gnome/Mutter/DisplayConfig"
TEMPORARY = 1


def _proxy():
    return Gio.DBusProxy.new_for_bus_sync(Gio.BusType.SESSION, Gio.DBusProxyFlags.NONE,
                                          None, BUS, PATH, BUS, None)


def extend(scale=None, vendor="MetaVendor"):
    """Returns the virtual monitor's connector name, or None if not found."""
    dc = _proxy()
    serial, monitors, logical, _props = dc.call_sync(
        "GetCurrentState", None, Gio.DBusCallFlags.NONE, -1, None).unpack()

    virtual = None
    for (connector, mvendor, _product, _serial), modes, _mprops in monitors:
        if mvendor == vendor:
            current = next((m for m in modes if m[6].get("is-current")), None)
            preferred = next((m for m in modes if m[6].get("is-preferred")), None)
            virtual = (connector, current or preferred or modes[0])
    if not virtual:
        return None
    connector, mode = virtual
    mode_id, width, height, _rate, pref_scale, scales, _mode_props = mode

    new_logical = []
    right_edge = 0
    # Mutter requires the layout's top-left corner at (0, 0): existing
    # monitors are shifted up so the topmost one starts at y=0.
    top = min((lm[1] for lm in logical if not any(m[0] == connector for m in lm[5])),
              default=0)
    for x, y, lscale, transform, primary, mons, _lprops in logical:
        if any(m[0] == connector for m in mons):
            continue
        y -= top
        entries = []
        for m in mons:
            mcon = m[0]
            mid = next(md[0] for (c, *_), mds, _ in monitors if c == mcon
                       for md in mds if md[6].get("is-current"))
            entries.append((mcon, mid, {}))
            for (c, *_), mds, _ in monitors:
                if c == mcon:
                    md = next(md for md in mds if md[6].get("is-current"))
                    w = md[1] if transform % 2 == 0 else md[2]
                    right_edge = max(right_edge, x + int(round(w / lscale)))
        new_logical.append((x, y, lscale, transform, primary, entries))

    vscale = scale or min(scales, key=lambda s: abs(s - 1.5))
    new_logical.append((right_edge, 0, vscale, 0, False, [(connector, mode_id, {})]))

    dc.call_sync(
        "ApplyMonitorsConfig",
        GLib.Variant("(uua(iiduba(ssa{sv}))a{sv})", (serial, TEMPORARY, new_logical, {})),
        Gio.DBusCallFlags.NONE, -1, None)
    return connector
