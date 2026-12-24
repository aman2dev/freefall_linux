#!/usr/bin/env python3
"""Toggle Freefall push-to-talk voice input.

The Freefall Linux client started with --voice listens on a local Unix
socket. Bind this script to Ctrl+Space in GNOME (or run it from a terminal)
to start recording, then press again to stop and send the request.
"""

from __future__ import annotations

import os
import socket
import subprocess
import sys


def socket_path() -> str:
    explicit = os.environ.get("FREEFALL_VOICE_SOCKET", "").strip()
    if explicit:
        return explicit
    runtime = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    return os.path.join(runtime or "/tmp", "freefall-voice.sock")


def notify(message: str, urgency: str = "normal") -> None:
    if os.environ.get("FREEFALL_PTT_NO_NOTIFY") == "1":
        return
    try:
        subprocess.Popen(
            ["notify-send", "-a", "Freefall", "-u", urgency, "Freefall", message],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    except OSError:
        pass


def main() -> int:
    command = (sys.argv[1] if len(sys.argv) > 1 else "toggle").strip().lower()
    path = socket_path()
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(3.0)
            s.connect(path)
            s.sendall((command + "\n").encode("utf-8"))
            with s.makefile("r", encoding="utf-8", errors="replace") as f:
                reply = f.readline().strip()
    except OSError as exc:
        message = "Freefall voice is not running. Start it with ./run-freefall-linux.sh live"
        print(f"{message} ({exc})", file=sys.stderr)
        if command not in {"status", "quit", "exit"}:
            notify(message, "critical")
        return 1

    if reply == "recording":
        notify("Listening... press Ctrl+Space again to stop")
    elif reply == "transcribing":
        notify("Transcribing...")
    elif reply.startswith("error:"):
        message = reply.split(":", 1)[1].strip() or "Voice input failed"
        print(message, file=sys.stderr)
        notify(message, "critical")
        return 1
    if reply:
        print(reply)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
