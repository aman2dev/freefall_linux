#!/usr/bin/env bash
# Run Freefall on Linux (Ubuntu 24.04 x86_64, X11 or Wayland).
#
#   ./run-freefall-linux.sh offline [request]   no screen capture, no portal, no network
#   ./run-freefall-linux.sh demo [request]      real screen capture, dry-run (prompts to share)
#   ./run-freefall-linux.sh live [client args]  real model + Drive actions + Ctrl+Space voice
#   ./run-freefall-linux.sh brain [serve args]  run only the brain (default port 8765)
#   ./run-freefall-linux.sh client [args]       run only the Linux client (brain must be running)
#   ./run-freefall-linux.sh voice-setup         install GNOME Ctrl+Space talk + Ctrl+Alt+Escape stop
#   ./run-freefall-linux.sh voice-status        show the GNOME shortcuts
#   ./run-freefall-linux.sh voice-remove        remove the GNOME shortcuts
#   ./run-freefall-linux.sh stt-setup [model]   install local Whisper STT (default whisper:small)
#   ./run-freefall-linux.sh mic-test [seconds]  record the mic, show level + local Whisper text
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP="${FREEFALL_APPIMAGE:-$ROOT/dist/Freefall-linux-x86_64.AppImage}"
CLIENT_BIN="${FREEFALL_CLIENT:-$ROOT/clients/target/release/freefall-linux}"
PY_BIN="${FREEFALL_PYTHON:-$ROOT/.scratch/appimg/squashfs-root/python/bin/python3}"
LOG="${FREEFALL_LOG:-$ROOT/.freefall-brain.log}"
VOICE_SOCKET="${FREEFALL_VOICE_SOCKET:-${XDG_RUNTIME_DIR:-/tmp}/freefall-voice.sock}"

cleanup() {
  local status=$?
  trap - EXIT HUP INT TERM
  if [ -n "${CLIENT_PID:-}" ]; then
    kill "$CLIENT_PID" 2>/dev/null || true
  fi
  if [ -n "${BRAIN_PID:-}" ]; then
    kill "$BRAIN_PID" 2>/dev/null || true
  fi
  if [ -n "${CLIENT_PID:-}" ]; then
    wait "$CLIENT_PID" 2>/dev/null || true
  fi
  if [ -n "${BRAIN_PID:-}" ]; then
    wait "$BRAIN_PID" 2>/dev/null || true
  fi
  if [ -n "${OWN_VOICE_SOCKET:-}" ]; then
    rm -f "$VOICE_SOCKET" 2>/dev/null || true
  fi
  exit "$status"
}
trap cleanup EXIT HUP INT TERM

# Load optional local .env (gitignored) so API keys stay out of git.
if [ -f "$ROOT/.env" ]; then
  set -a
  # shellcheck disable=SC1091
  . "$ROOT/.env"
  set +a
fi

usage() {
  sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
}

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then
  usage
  exit 0
fi

if [ ! -x "$APP" ]; then
  echo "Freefall AppImage not found or not executable: $APP" >&2
  exit 1
fi

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}

run_client() {
  if [ -x "$CLIENT_BIN" ]; then
    "$CLIENT_BIN" "$@"
  else
    echo "Note: rebuilt client not found at $CLIENT_BIN; using the AppImage client (no HUD/Drop overlay)." >&2
    "$APP" client "$@"
  fi
}

ensure_python() {
  if [ -x "$PY_BIN" ]; then
    return 0
  fi
  echo "Extracting the AppImage's Python runtime under .scratch/appimg..." >&2
  mkdir -p "$ROOT/.scratch/appimg"
  (cd "$ROOT/.scratch/appimg" && "$APP" --appimage-extract >/dev/null)
  if [ ! -x "$PY_BIN" ]; then
    echo "Could not find the AppImage Python runtime at $PY_BIN" >&2
    exit 1
  fi
}

# Run the checkout's brain source (includes the Linux open prompt and fixes)
# with the AppImage's bundled Python and dependencies.
run_brain() {
  ensure_python
  exec "$PY_BIN" -I -c 'import sys; path = sys.argv.pop(1); sys.path.insert(0, path); from freefall.cli import main; sys.argv[0] = "freefall-brain"; sys.exit(main())' "$ROOT/src" serve "$@"
}

run_client_tracked() {
  run_client "$@" &
  CLIENT_PID=$!
  local status=0
  wait "$CLIENT_PID" || status=$?
  CLIENT_PID=
  return "$status"
}

start_local_brain() { # start_local_brain <port> <brain args...>
  local port="$1"
  shift
  ensure_python
  run_brain --host 127.0.0.1 --port "$port" "$@" >"$LOG" 2>&1 &
  BRAIN_PID=$!
  if ! python3 - "$port" <<'PY'
import socket, sys, time
port = int(sys.argv[1])
for _ in range(100):
    s = socket.socket()
    s.settimeout(0.2)
    if s.connect_ex(("127.0.0.1", port)) == 0:
        sys.exit(0)
    time.sleep(0.1)
sys.exit(1)
PY
  then
    echo "The brain did not start. Log ($LOG):" >&2
    tail -40 "$LOG" >&2 || true
    exit 1
  fi
}

cmd="${1:-live}"
case "$cmd" in
  offline)
    REQUEST="${2:-show me a dry run}"
    PORT="$(free_port)"
    start_local_brain "$PORT" --provider fake:demo --decider local
    run_client --brain "ws://127.0.0.1:$PORT/v1/session" --fake --mode dry-run --seconds 15 --text "$REQUEST"
    ;;
  demo)
    REQUEST="${2:-show me a dry run}"
    PORT="$(free_port)"
    start_local_brain "$PORT" --provider fake:demo --decider local
    echo "A screen-sharing permission dialog will open (GNOME Wayland portal). Pick a screen and click Share."
    echo "This is Dry-run mode: Freefall plans and prints commands but posts no input. Press Esc twice to stop."
    run_client --brain "ws://127.0.0.1:$PORT/v1/session" --mode dry-run --text "$REQUEST"
    ;;
  live)
    shift
    if [ ! -f "$HOME/.config/freefall/config.toml" ] && [ -z "${OPENROUTER_API_KEY:-}${OPENAI_API_KEY:-}${ANTHROPIC_API_KEY:-}${GEMINI_API_KEY:-}" ]; then
      echo "No Freefall config or provider API key found." >&2
      echo "Create ~/.config/freefall/config.toml and export a key, or run './run-freefall-linux.sh demo' first." >&2
      exit 1
    fi
    if [ ! -x "$CLIENT_BIN" ]; then
      echo "The rebuilt Linux client was not found: $CLIENT_BIN" >&2
      echo "Build it first with: ./build-freefall-linux-client.sh" >&2
      exit 1
    fi
    if grep -q 'gemini' "$HOME/.config/freefall/config.toml" 2>/dev/null && [ -z "${GEMINI_API_KEY:-}${GOOGLE_API_KEY:-}" ]; then
      echo "Warning: GEMINI_API_KEY is empty. Put your key in $ROOT/.env (GEMINI_API_KEY=...) or model and voice requests will fail." >&2
    fi
    PORT="$(free_port)"
    # Let the brain accept the client's explicit Drive consent. The portal
    # dialog still asks the user to allow screen sharing and remote input.
    export FREEFALL_DRIVE_ALLOWED=1
    brain_extra=()
    if [ -n "${FREEFALL_RUNS_DIR:-}" ]; then
      brain_extra+=(--runs-dir "$FREEFALL_RUNS_DIR")
    fi
    start_local_brain "$PORT" "${brain_extra[@]}"
    use_voice=1
    has_confirm=0
    for arg in "$@"; do
      case "$arg" in
        --text|--text=*) use_voice=0 ;;
        --confirm|--confirm=*) has_confirm=1 ;;
      esac
    done
    # Headless live use needs to answer the brain's safety confirmations
    # (typing text with spaces or pressing Return in full-screen Drive asks
    # because the focused element is unknown). Approve them by default in
    # this explicitly consented Drive mode; pass --confirm no to deny them.
    if [ "$has_confirm" -eq 0 ]; then
      set -- --confirm yes "$@"
    fi
    if command -v gsettings >/dev/null 2>&1; then
      python3 "$ROOT/freefall-voice-shortcut.py" ensure || true
    fi
    if [ "$use_voice" -eq 1 ]; then
      rm -f "$VOICE_SOCKET" 2>/dev/null || true
      OWN_VOICE_SOCKET=1
      echo "Live Drive mode: after approving the portal dialog, tick \"Allow Remote Interaction\" (it is off by default), pick the screen, then click Share."
      echo "Live mode streams your microphone and screen frames to the Live model while it is on."
      echo "Safety confirmations are approved automatically (pass --confirm no to deny them)."
      echo "Voice: press Ctrl+Space to start/stop talking (or run ./freefall-ptt.py). Stop everything: Ctrl+Alt+Escape. Ctrl+C exits."
      run_client_tracked --brain "ws://127.0.0.1:$PORT/v1/session" --mode drive --allow-drive --voice --live "$@"
    else
      echo "Live Drive mode: after approving the portal dialog, tick \"Allow Remote Interaction\" (it is off by default), pick the screen, then click Share."
      echo "Live mode streams your microphone and screen frames to the Live model while it is on."
      echo "Safety confirmations are approved automatically (pass --confirm no to deny them)."
      echo "Stop everything: Ctrl+Alt+Escape (Wayland) or Esc twice (X11)."
      run_client_tracked --brain "ws://127.0.0.1:$PORT/v1/session" --mode drive --allow-drive --live "$@"
    fi
    ;;
  brain)
    shift
    run_brain "$@"
    ;;
  client)
    shift
    exec "$APP" client "$@"
    ;;
  voice-setup)
    python3 "$ROOT/freefall-voice-shortcut.py" install
    ;;
  voice-status)
    python3 "$ROOT/freefall-voice-shortcut.py" status
    ;;
  voice-remove)
    python3 "$ROOT/freefall-voice-shortcut.py" remove
    ;;
  stt-setup)
    ensure_python
    MODEL="${2:-whisper:small}"
    echo "Installing local speech packages into the AppImage Python runtime..."
    "$PY_BIN" -m pip install --disable-pip-version-check --no-warn-script-location \
      "onnx-asr==0.13.0" "onnxruntime==1.23.2" "numpy==2.5.5" \
      "flatbuffers==26.12.11" "protobuf==7.37.0" "sympy==1.14.0" \
      "mpmath==1.3.0" "coloredlogs==15.0.1" "humanfriendly==10.1" "packaging==26.4"
    "$PY_BIN" -I -c 'import sys; path = sys.argv.pop(1); sys.path.insert(0, path); from freefall.cli import main; sys.argv[0] = "freefall"; sys.exit(main())' \
      "$ROOT/src" speech-model install "$MODEL"
    ;;
  mic-test)
    ensure_python
    exec "$PY_BIN" -I "$ROOT/freefall-mic-test.py" "${2:-5}" "${3:-whisper:small}"
    ;;
  *)
    echo "Unknown command: $cmd" >&2
    usage >&2
    exit 2
    ;;
esac
