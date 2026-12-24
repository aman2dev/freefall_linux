#!/usr/bin/env python3
"""Install or remove the GNOME shortcuts for Freefall voice and stop.

Usage:
  ./freefall-voice-shortcut.py install    # bind Ctrl+Space talk, Ctrl+Alt+Escape stop
  ./freefall-voice-shortcut.py ensure     # install only if not already up to date
  ./freefall-voice-shortcut.py remove     # unbind both shortcuts
  ./freefall-voice-shortcut.py status     # show the current shortcuts

Set FREEFALL_PTT_BINDING to choose another talk key combination, e.g.
FREEFALL_PTT_BINDING='<Control><Shift>space'.
Set FREEFALL_STOP_BINDING to choose another stop key combination.
"""

from __future__ import annotations

import ast
import os
import shlex
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PTT = ROOT / "freefall-ptt.py"
STOP = ROOT / "freefall-stop.py"
MEDIA_KEYS = "org.gnome.settings-daemon.plugins.media-keys"
BASE = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings"
CUSTOM_PATH = f"{BASE}/freefall-voice/"
STOP_PATH = f"{BASE}/freefall-stop/"
CUSTOM_SCHEMA = f"org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:{CUSTOM_PATH}"
STOP_SCHEMA = f"org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:{STOP_PATH}"
DEFAULT_BINDING = "<Control>space"
DEFAULT_STOP_BINDING = "<Control><Alt>Escape"
NAME = "Freefall voice"
STOP_NAME = "Freefall stop"


@dataclass(frozen=True)
class Shortcut:
    path: str
    schema: str
    name: str
    script: Path
    binding: str
    command: str


def gsettings(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["gsettings", *args],
        text=True,
        capture_output=True,
        check=check,
    )


def parse_list(raw: str) -> list[str]:
    value = raw.strip()
    if value.startswith("@as"):
        value = value[3:].strip()
    try:
        parsed = ast.literal_eval(value)
    except (SyntaxError, ValueError):
        return []
    return [str(item) for item in parsed] if isinstance(parsed, (list, tuple)) else []


def parse_string(raw: str) -> str:
    value = raw.strip()
    try:
        parsed = ast.literal_eval(value)
    except (SyntaxError, ValueError):
        return value.strip("'\"")
    return parsed if isinstance(parsed, str) else ""


def binding_from_env(env_name: str, default: str) -> str:
    return os.environ.get(env_name, "").strip() or default


def desired_shortcuts() -> list[Shortcut]:
    return [
        Shortcut(
            CUSTOM_PATH,
            CUSTOM_SCHEMA,
            NAME,
            PTT,
            binding_from_env("FREEFALL_PTT_BINDING", DEFAULT_BINDING),
            shlex.quote(str(PTT)),
        ),
        Shortcut(
            STOP_PATH,
            STOP_SCHEMA,
            STOP_NAME,
            STOP,
            binding_from_env("FREEFALL_STOP_BINDING", DEFAULT_STOP_BINDING),
            shlex.quote(str(STOP)),
        ),
    ]


def custom_entries() -> list[str]:
    try:
        return parse_list(gsettings("get", MEDIA_KEYS, "custom-keybindings").stdout)
    except (OSError, subprocess.CalledProcessError):
        return []


def save_entries(entries: list[str]) -> None:
    text = "[" + ", ".join(repr(entry) for entry in entries) + "]"
    gsettings("set", MEDIA_KEYS, "custom-keybindings", text)


def read_shortcut(shortcut: Shortcut) -> tuple[str, str]:
    binding = parse_string(gsettings("get", shortcut.schema, "binding", check=False).stdout or "")
    command = parse_string(gsettings("get", shortcut.schema, "command", check=False).stdout or "")
    return binding, command


def binding_conflict(shortcut: Shortcut, entries: list[str], all_shortcuts: list[Shortcut]) -> str | None:
    own_paths = {s.path for s in all_shortcuts}
    for entry in entries:
        if entry in own_paths:
            continue
        schema = f"org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:{entry}"
        result = gsettings("get", schema, "binding", check=False)
        other = parse_string(result.stdout or "")
        if result.returncode == 0 and other.lower() == shortcut.binding.lower():
            return entry
    for other in all_shortcuts:
        if other.path != shortcut.path and other.binding.lower() == shortcut.binding.lower():
            return other.path
    return None


def shortcuts_ready(shortcuts: list[Shortcut], entries: list[str]) -> bool:
    for shortcut in shortcuts:
        if shortcut.path not in entries:
            return False
        if read_shortcut(shortcut) != (shortcut.binding, shortcut.command):
            return False
    return True


def install(only_if_needed: bool = False) -> int:
    shortcuts = desired_shortcuts()
    for shortcut in shortcuts:
        if not shortcut.script.exists():
            print(f"Missing shortcut helper: {shortcut.script}", file=sys.stderr)
            return 1
    try:
        schemas = gsettings("list-schemas").stdout.split()
    except (OSError, subprocess.CalledProcessError):
        print("gsettings is not available; these shortcuts are for GNOME.", file=sys.stderr)
        return 1
    if MEDIA_KEYS not in schemas:
        print("GNOME media-keys schemas are not installed; cannot add global shortcuts.", file=sys.stderr)
        return 1

    entries = custom_entries()
    if only_if_needed and shortcuts_ready(shortcuts, entries):
        print(f"Voice shortcut {shortcuts[0].binding} and stop shortcut {shortcuts[1].binding} are ready.")
        return 0

    for shortcut in shortcuts:
        conflict = binding_conflict(shortcut, entries, shortcuts)
        if conflict:
            print(
                f"Cannot bind {shortcut.binding}: custom shortcut {conflict} already uses it. "
                "Choose another combination with FREEFALL_PTT_BINDING / FREEFALL_STOP_BINDING or remove that shortcut first.",
                file=sys.stderr,
            )
            return 1
        if shortcut.binding.lower() == shortcuts[0].binding.lower() and shortcut.path != shortcuts[0].path:
            print("Voice and stop shortcuts cannot use the same key combination.", file=sys.stderr)
            return 1

    try:
        for shortcut in shortcuts:
            gsettings("set", shortcut.schema, "name", shortcut.name)
            gsettings("set", shortcut.schema, "command", shortcut.command)
            gsettings("set", shortcut.schema, "binding", shortcut.binding)
        new_entries = list(entries)
        for shortcut in shortcuts:
            if shortcut.path not in new_entries:
                new_entries.append(shortcut.path)
        if new_entries != entries:
            save_entries(new_entries)
    except subprocess.CalledProcessError as exc:
        detail = (exc.stderr or exc.stdout or "").strip()
        print(f"Could not install the GNOME shortcuts: {detail or exc}", file=sys.stderr)
        return 1
    print(f"Voice shortcut installed: {shortcuts[0].binding} -> {shortcuts[0].script}")
    print(f"Stop shortcut installed:  {shortcuts[1].binding} -> {shortcuts[1].script}")
    return 0


def remove() -> int:
    shortcuts = desired_shortcuts()
    paths = {s.path for s in shortcuts}
    try:
        entries = [entry for entry in custom_entries() if entry not in paths]
        save_entries(entries)
        for shortcut in shortcuts:
            for key in ("name", "command", "binding"):
                gsettings("reset", shortcut.schema, key, check=False)
    except (OSError, subprocess.CalledProcessError) as exc:
        print(f"Could not remove the GNOME shortcuts: {exc}", file=sys.stderr)
        return 1
    print("Voice and stop shortcuts removed.")
    return 0


def status() -> int:
    try:
        entries = custom_entries()
    except OSError as exc:
        print(f"Cannot read GNOME shortcuts: {exc}", file=sys.stderr)
        return 1
    shortcuts = desired_shortcuts()
    for shortcut in shortcuts:
        label = "Voice shortcut" if shortcut.path == CUSTOM_PATH else "Stop shortcut"
        if shortcut.path not in entries:
            print(f"{label} is not installed.")
            continue
        binding, command = read_shortcut(shortcut)
        print(f"{label}: {binding} -> {command}")
    return 0


def main() -> int:
    action = (sys.argv[1] if len(sys.argv) > 1 else "status").strip().lower()
    if action == "install":
        return install()
    if action == "ensure":
        return install(only_if_needed=True)
    if action == "remove" or action == "uninstall":
        return remove()
    if action == "status":
        return status()
    print(f"usage: {Path(sys.argv[0]).name} install|ensure|remove|status", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
