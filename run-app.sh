#!/usr/bin/env bash
# Reliable launcher for the lsfg-vfi AppImage.
set -euo pipefail
cd "$(dirname "$0")"
APP="src-tauri/target/release/bundle/appimage/lsfg-vfi_0.1.0_amd64.AppImage"

# Some desktop environments do not expose these to AppImages launched by
# double-click. Set them explicitly before exec.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}"
export DISPLAY="${DISPLAY:-:1}"

echo "Starting lsfg-vfi..."
exec "$APP" --appimage-extract-and-run "$@"
