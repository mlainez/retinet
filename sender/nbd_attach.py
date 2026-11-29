"""NBD client in pure Python: attaches a remote export as /dev/nbdN.

Does what nbd-client does, so the sender needs no extra package (Bluefin and
other image-based systems ship the kernel's nbd driver but not nbd-client):
the fixed-newstyle handshake (NBD_OPT_LIST, NBD_OPT_GO, or EXPORT_NAME on
servers without GO), then the connected socket is handed to the kernel with
the nbd ioctls. NBD_DO_IT blocks for the life of the connection, so it runs
in a forked child per device.
"""

import fcntl
import os
import socket
import struct
import time

NBD_PORT = 10809

# Handshake (doc/proto.md of the NBD project)
NBDMAGIC = b"NBDMAGIC"
IHAVEOPT = 0x49484156454F5054
REPLY_MAGIC = 0x3E889045565A9
FLAG_FIXED_NEWSTYLE = 1 << 0
FLAG_NO_ZEROES = 1 << 1
OPT_EXPORT_NAME, OPT_ABORT, OPT_LIST, OPT_GO = 1, 2, 3, 7
REP_ACK, REP_SERVER, REP_INFO = 1, 2, 3
REP_ERR_UNSUP = (1 << 31) + 1
INFO_EXPORT = 0
TFLAG_READ_ONLY = 1 << 1

# linux/nbd.h: _IO(0xab, n)
NBD_SET_SOCK, NBD_SET_BLKSIZE, NBD_DO_IT, NBD_CLEAR_SOCK = 0xAB00, 0xAB01, 0xAB03, 0xAB04
NBD_CLEAR_QUE, NBD_DISCONNECT, NBD_SET_TIMEOUT, NBD_SET_FLAGS = 0xAB05, 0xAB08, 0xAB09, 0xAB0A
NBD_SET_SIZE_BLOCKS = 0xAB07
BLKRRPART = 0x125F  # linux/fs.h: _IO(0x12, 95)


class NbdError(Exception):
    pass


def _recv(sock, n):
    buf = b""
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise NbdError("server closed the connection")
        buf += chunk
    return buf


def _handshake(host, port, timeout):
    sock = socket.create_connection((host, port), timeout=timeout)
    if _recv(sock, 8) != NBDMAGIC or struct.unpack(">Q", _recv(sock, 8))[0] != IHAVEOPT:
        sock.close()
        raise NbdError("not a newstyle NBD server")
    (flags,) = struct.unpack(">H", _recv(sock, 2))
    if not flags & FLAG_FIXED_NEWSTYLE:
        sock.close()
        raise NbdError("server does not speak fixed newstyle")
    client = FLAG_FIXED_NEWSTYLE | (flags & FLAG_NO_ZEROES)
    sock.sendall(struct.pack(">I", client))
    return sock, bool(client & FLAG_NO_ZEROES)


def _option(sock, opt, data=b""):
    sock.sendall(struct.pack(">QII", IHAVEOPT, opt, len(data)) + data)


def _reply(sock):
    magic, _opt, rtype, length = struct.unpack(">QIII", _recv(sock, 20))
    if magic != REPLY_MAGIC:
        raise NbdError("bad option reply")
    return rtype, _recv(sock, length)


def list_exports(host, port=NBD_PORT, timeout=5):
    """Export names the server offers to this machine."""
    sock, _ = _handshake(host, port, timeout)
    try:
        _option(sock, OPT_LIST)
        names = []
        while True:
            rtype, data = _reply(sock)
            if rtype == REP_SERVER:
                (n,) = struct.unpack(">I", data[:4])
                names.append(data[4:4 + n].decode(errors="replace"))
            elif rtype == REP_ACK:
                break
            else:
                raise NbdError(f"export list refused (reply {rtype:#x})")
        _option(sock, OPT_ABORT)
        return names
    finally:
        sock.close()


def _open_export(host, port, name, timeout):
    """Returns (socket in transmission phase, size, transmission flags)."""
    sock, no_zeroes = _handshake(host, port, timeout)
    raw = name.encode()
    _option(sock, OPT_GO, struct.pack(">I", len(raw)) + raw + struct.pack(">H", 0))
    size = tflags = None
    while True:
        rtype, data = _reply(sock)
        if rtype == REP_INFO and struct.unpack(">H", data[:2])[0] == INFO_EXPORT:
            size, tflags = struct.unpack(">QH", data[2:12])
        elif rtype == REP_ACK:
            break
        elif rtype == REP_ERR_UNSUP:
            # Old server: NBD_OPT_EXPORT_NAME ends the handshake directly.
            _option(sock, OPT_EXPORT_NAME, raw)
            size, tflags = struct.unpack(">QH", _recv(sock, 10))
            if not no_zeroes:
                _recv(sock, 124)
            break
        elif rtype & (1 << 31):
            sock.close()
            raise NbdError(f"export {name!r} refused (reply {rtype:#x})")
    if size is None:
        sock.close()
        raise NbdError(f"no size for export {name!r}")
    sock.settimeout(None)
    return sock, size, tflags


def attach(host, name, dev, port=NBD_PORT, timeout=5):
    """Connects export name to dev (/dev/nbdN). Returns the pid of the child
    that holds the connection; the device is usable when this returns."""
    sock, size, tflags = _open_export(host, port, name, timeout)
    pid = os.fork()
    if pid == 0:
        code = 1
        try:
            fd = os.open(dev, os.O_RDWR)
            # ioctl's integer argument is a C int: give the size in blocks.
            bs = 4096 if size % 4096 == 0 else 512
            fcntl.ioctl(fd, NBD_SET_BLKSIZE, bs)
            fcntl.ioctl(fd, NBD_SET_SIZE_BLOCKS, size // bs)
            fcntl.ioctl(fd, NBD_SET_FLAGS, tflags)
            fcntl.ioctl(fd, NBD_SET_TIMEOUT, 30)
            fcntl.ioctl(fd, NBD_SET_SOCK, sock.fileno())
            fcntl.ioctl(fd, NBD_DO_IT)  # until disconnect or connection loss
            code = 0
        except OSError:
            pass
        finally:
            try:
                fcntl.ioctl(fd, NBD_CLEAR_QUE)
                fcntl.ioctl(fd, NBD_CLEAR_SOCK)
            except (OSError, UnboundLocalError):
                pass
            os._exit(code)
    sock.close()
    # The kernel publishes the serving pid once NBD_DO_IT runs.
    pidfile = f"/sys/block/{os.path.basename(dev)}/pid"
    for _ in range(100):
        if os.path.exists(pidfile):
            # The kernel scans the partition table only when asked (or on
            # the next open); without it no nbdNpM devices appear.
            try:
                fd = os.open(dev, os.O_RDONLY)
                try:
                    fcntl.ioctl(fd, BLKRRPART)
                finally:
                    os.close(fd)
            except OSError:
                pass
            return pid
        if os.waitpid(pid, os.WNOHANG)[0]:
            raise NbdError(f"kernel refused {dev} for {name!r}")
        time.sleep(0.05)
    raise NbdError(f"{dev} did not come up for {name!r}")


def detach(dev, pid=None):
    try:
        fd = os.open(dev, os.O_RDWR)
        try:
            fcntl.ioctl(fd, NBD_DISCONNECT)
            fcntl.ioctl(fd, NBD_CLEAR_SOCK)
        finally:
            os.close(fd)
    except OSError:
        pass
    if pid:
        for _ in range(50):
            try:
                if os.waitpid(pid, os.WNOHANG)[0]:
                    return
            except ChildProcessError:
                return
            time.sleep(0.1)
