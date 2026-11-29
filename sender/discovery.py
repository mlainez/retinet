"""Finding the iMac on the LAN, and telling the desktop what the sender does.

The iMac's tdm broadcasts "TDM-HERE <ip>" to UDP port 4996 every second,
idle or streaming. Status is written as JSON to $XDG_RUNTIME_DIR/tdm/status.json
for the GNOME extension.
"""

import json
import os
import socket
import time

from gi.repository import GLib

BEACON_PORT = 4996


class Beacon:
    def __init__(self):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("", BEACON_PORT))
        self.last_seen = {}  # ip -> monotonic time

    def _read(self, timeout):
        self.sock.settimeout(timeout)
        try:
            data, _ = self.sock.recvfrom(128)
        except (BlockingIOError, socket.timeout):
            return None
        parts = data.decode(errors="replace").split()
        if len(parts) == 2 and parts[0] == "TDM-HERE":
            self.last_seen[parts[1]] = time.monotonic()
            return parts[1]
        return None

    def wait(self):
        """Blocks until an iMac announces itself; returns its IP."""
        while True:
            ip = self._read(None)
            if ip:
                return ip

    def drain(self):
        while self._read(0):
            pass

    def age(self, ip):
        """Seconds since ip was last heard, or None if never."""
        t = self.last_seen.get(ip)
        return None if t is None else time.monotonic() - t


def status_path():
    return os.path.join(GLib.get_user_runtime_dir(), "tdm", "status.json")


def write_status(state, **fields):
    path = status_path()
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump({"state": state, **fields}, f)
    os.replace(tmp, path)
