#!/usr/bin/env python3
"""Record from the default Linux microphone, print its level and local
Whisper transcript, and save the raw PCM for debugging.

Usage: ./freefall-mic-test.py [seconds] [model]
"""

from __future__ import annotations

import math
import shutil
import struct
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
RATE = 24_000
OUT = Path(__file__).resolve().parent / ".scratch" / "mic-test.pcm"


def main() -> int:
    seconds = float(sys.argv[1]) if len(sys.argv) > 1 else 5.0
    model = sys.argv[2] if len(sys.argv) > 2 else "whisper:small"
    seconds = max(1.0, min(seconds, 30.0))

    device = "@DEFAULT_SOURCE@"
    if shutil.which("parecord"):
        cmd = [
            "parecord", "--raw", "--format=s16le", f"--rate={RATE}", "--channels=1",
            "--latency-msec=20", "--client-name=FreefallMicTest", f"--device={device}",
        ]
    elif shutil.which("pw-record"):
        cmd = [
            "pw-record", f"--rate={RATE}", "--channels=1", "--format=s16",
            "--latency=20ms", "-",
        ]
    else:
        print("No parecord or pw-record found (install pulseaudio-utils or pipewire-bin).", file=sys.stderr)
        return 1

    OUT.parent.mkdir(parents=True, exist_ok=True)
    print(f"Recording {seconds:.0f}s from the default microphone. Speak now...", flush=True)
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    with OUT.open("wb") as f:
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            chunk = proc.stdout.read(4096)
            if chunk:
                f.write(chunk)
                continue
            if proc.poll() is not None:
                break
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    err = proc.stderr.read().decode("utf-8", "replace").strip() if proc.stderr else ""
    pcm = OUT.read_bytes()
    if not pcm:
        print(f"No audio recorded ({err or 'recorder exited immediately'}).", file=sys.stderr)
        return 1

    n = len(pcm) // 2
    samples = struct.unpack(f"<{n}h", pcm[: n * 2]) if n else ()
    rms = math.sqrt(sum(x * x for x in samples) / max(n, 1)) / 32768.0
    peak = max((abs(x) for x in samples), default=0) / 32768.0
    rms_db = 20 * math.log10(max(rms, 1e-9))
    peak_db = 20 * math.log10(max(peak, 1e-9))
    print(f"Saved {len(pcm)} bytes ({n / RATE:.2f}s at {RATE} Hz) to {OUT}")
    print(f"Level: RMS {rms_db:.1f} dBFS, peak {peak_db:.1f} dBFS")

    sys.path.insert(0, str(ROOT / "src"))
    from freefall.audio import local_speech
    from freefall.audio.utterance import heard_speech

    print(f"Energy gate (heard_speech): {heard_speech(pcm, RATE)}")
    if why := local_speech.problem(model):
        print(f"Local speech unavailable: {why}", file=sys.stderr)
        return 2
    print("Transcribing with local Whisper...", flush=True)
    try:
        text = local_speech._run(model, pcm, RATE)
    except Exception as exc:  # noqa: BLE001 - show the diagnostic to the user
        print(f"Local speech failed: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 2
    print(f"Transcript: {text!r}")
    return 0 if text else 3


if __name__ == "__main__":
    raise SystemExit(main())
