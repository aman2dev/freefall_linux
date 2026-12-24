#!/usr/bin/env bash
# Build the Freefall Linux client from source with Wayland/PipeWire capture
# and push-to-talk voice input. Needs cargo/rustc; build-only headers come from
# Ubuntu's libpipewire-0.3-dev and libspa-0.2-dev debs extracted under .scratch
# (no sudo). Produces clients/target/release/freefall-linux.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEPS="$ROOT/.scratch/deps"
DEBS="$ROOT/.scratch/pwdeb"
PC_DIR="$DEPS/usr/lib/x86_64-linux-gnu/pkgconfig"

if [ ! -f "$PC_DIR/libpipewire-0.3.pc" ] || [ ! -f "$PC_DIR/libspa-0.2.pc" ]; then
  echo "Preparing PipeWire build headers under .scratch/deps..." >&2
  rm -rf "$DEPS" "$DEBS"
  mkdir -p "$DEPS/usr/include" "$DEPS/usr/lib/x86_64-linux-gnu" "$DEPS/lib" "$DEBS"
  (
    cd "$DEBS"
    apt-get download libpipewire-0.3-dev libspa-0.2-dev
    mkdir -p root pipewire spa
    dpkg-deb -x libpipewire-0.3-dev_*.deb root
    for f in libspa-0.2-dev_*.deb; do dpkg-deb -x "$f" spa; done
  )
  cp -a "$DEBS/root/usr/include/pipewire-0.3" "$DEPS/usr/include/"
  cp -a "$DEBS/spa/usr/include/spa-0.2" "$DEPS/usr/include/"
  ln -sf /lib/x86_64-linux-gnu/libpipewire-0.3.so.0 "$DEPS/usr/lib/x86_64-linux-gnu/libpipewire-0.3.so"
  mkdir -p "$PC_DIR"
  cat > "$PC_DIR/libpipewire-0.3.pc" <<EOF
prefix=$DEPS/usr
includedir=\${prefix}/include
libdir=\${prefix}/lib/x86_64-linux-gnu

Name: libpipewire
Description: PipeWire Interface
Version: 1.0.5
Requires: libspa-0.2
Libs: -L\${libdir} -lpipewire-0.3
Cflags: -I\${includedir}/pipewire-0.3 -D_REENTRANT
EOF
  cat > "$PC_DIR/libspa-0.2.pc" <<EOF
prefix=$DEPS/usr
includedir=\${prefix}/include
libdir=\${prefix}/lib/x86_64-linux-gnu

Name: libspa
Description: Simple Plugin API
Version: 0.2
Cflags: -I\${includedir}/spa-0.2 -D_REENTRANT
EOF
else
  ln -sf /lib/x86_64-linux-gnu/libpipewire-0.3.so.0 "$DEPS/usr/lib/x86_64-linux-gnu/libpipewire-0.3.so"
fi

mkdir -p "$DEPS/lib"
if [ ! -e "$DEPS/lib/libclang.so" ]; then
  libclang="$(ldconfig -p | awk '/libclang-[0-9]+\.so\./ {print $NF; exit}')"
  if [ -z "$libclang" ]; then
    echo "libclang runtime not found (needed by bindgen to build pipewire-sys)" >&2
    exit 1
  fi
  ln -sf "$libclang" "$DEPS/lib/libclang.so"
fi

gcc_include="$(gcc -print-file-name=include)"
export PKG_CONFIG_PATH="$PC_DIR${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export LIBCLANG_PATH="$DEPS/lib"
export BINDGEN_EXTRA_CLANG_ARGS="-I$gcc_include -I/usr/include/x86_64-linux-gnu -I/usr/include"

cargo build --locked --release --manifest-path "$ROOT/clients/Cargo.toml" -p freefall-linux --features pipewire "$@"
echo "Built: $ROOT/clients/target/release/freefall-linux"

# Small click-through X11/XWayland overlay helper (HUD + animated Drop cursor).
OVERLAY_SRC="$ROOT/clients/linux/overlay/freefall-overlay.c"
OVERLAY_BIN="$ROOT/clients/target/release/freefall-overlay"
if command -v cc >/dev/null 2>&1 && pkg-config --exists pangocairo x11 xext cairo; then
  # shellcheck disable=SC2046
  cc -O2 -Wall -Wextra -Wno-unused-parameter -o "$OVERLAY_BIN" "$OVERLAY_SRC" \
    $(pkg-config --cflags --libs pangocairo x11 xext cairo) -lm
  echo "Built: $OVERLAY_BIN"
else
  echo "warning: overlay helper not built (needs a C compiler and pangocairo x11 xext cairo dev packages)" >&2
fi
