#!/usr/bin/env bash
# Reliable launcher for the lsfg-vfi AppImage (version-agnostic).
set -euo pipefail
cd "$(dirname "$0")"

APP="$(find src-tauri/target/release/bundle/appimage -maxdepth 1 -name 'lsfg-vfi_*.AppImage' -print -quit 2>/dev/null || true)"
if [ -z "$APP" ]; then
  echo "No AppImage found. Build it first with: ./scripts/build-app.sh" >&2
  exit 1
fi

# Some desktop environments do not expose these to AppImages launched by
# double-click. Set them explicitly before exec.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}"
export DISPLAY="${DISPLAY:-:1}"

echo "Starting $APP..."
exec "$APP" --appimage-extract-and-run "$@"
