#!/usr/bin/env bash
# Reliable launcher for the lsfg-vfi AppImage.
# Prefers the installed AppImage, then falls back to a local build.
set -euo pipefail

APP="$HOME/.local/bin/lsfg-vfi.AppImage"
if [ ! -f "$APP" ]; then
  APP="$(find "$(dirname "$0")/src-tauri/target/release/bundle/appimage" \
    -maxdepth 1 -name 'lsfg-vfi_*.AppImage' -print -quit 2>/dev/null || true)"
fi
if [ -z "$APP" ] || [ ! -f "$APP" ]; then
  echo "No AppImage found. Run ./scripts/install.sh first." >&2
  exit 1
fi

# Some desktop environments do not expose these to AppImages launched by
# double-click. Set them explicitly before exec.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}"
export DISPLAY="${DISPLAY:-:1}"

exec "$APP" --appimage-extract-and-run "$@"
