#!/usr/bin/env python3
"""Signal the Freefall Linux client to stop everything now.

On Wayland without the GlobalShortcuts portal (GNOME 46), bind this script to
Ctrl+Alt+Escape in GNOME. It connects to the client's local stop socket, which
is the same as pressing Esc twice on X11: queued commands are cancelled and
held keys or buttons are released.
"""

from __future__ import annotations

import os
import socket
import subprocess
import sys


def socket_path() -> str:
    explicit = os.environ.get("FREEFALL_STOP_SOCKET", "").strip()
    if explicit:
        return explicit
    runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    return os.path.join(runtime or "/tmp", "freefall-stop.sock")


def notify(message: str) -> None:
    if os.environ.get("FREEFALL_STOP_NO_NOTIFY") == "1":
        return
    try:
        subprocess.Popen(
            ["notify-send", "-a", "Freefall", "-u", "critical", "Freefall", message],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        pass


def main() -> int:
    path = socket_path()
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(2.0)
            s.connect(path)
            s.sendall(b"stop\n")
            s.shutdown(socket.SHUT_WR)
    except OSError as exc:
        message = "Freefall is not running; nothing to stop"
        print(f"{message} ({exc})", file=sys.stderr)
        notify(message)
        return 1
    print("stop sent")
    notify("Stopped")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
