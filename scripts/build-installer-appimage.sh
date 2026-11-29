#!/usr/bin/env bash
# Build a standalone INSTALLER AppImage.
#
# This AppImage contains no compiled lsfg-vk code. When launched it runs the
# bundled install.sh, which fetches lsfg-vfi source, compiles the bridge from
# the user's own lsfg-vk source, builds the app AppImage, and installs it.
#
# Output: build/lsfg-vfi-installer-x86_64.AppImage

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STAGE="$ROOT/build/installer-appdir"
OUT="$ROOT/build/lsfg-vfi-installer-x86_64.AppImage"
CACHED_TOOL="$HOME/.cache/tauri/linuxdeploy-plugin-appimage.AppImage"

# Locate appimagetool — system install first, then the copy Tauri cached.
TOOL=""
if command -v appimagetool >/dev/null 2>&1; then
  TOOL="$(command -v appimagetool)"
elif [ -f "$CACHED_TOOL" ]; then
  TMP="$(mktemp -d)"
  (cd "$TMP" && "$CACHED_TOOL" --appimage-extract >/dev/null 2>&1)
  TOOL="$TMP/squashfs-root/appimagetool-prefix/usr/bin/appimagetool"
fi
if [ -z "$TOOL" ] || [ ! -x "$TOOL" ]; then
  echo "appimagetool not found. Install it or run a Tauri build once." >&2
  exit 1
fi
# The cached tool is extracted into a prefix with its own mksquashfs; make it
# discoverable so appimagetool doesn't demand a system copy.
export PATH="$(dirname "$TOOL"):$PATH"

rm -rf "$STAGE"
mkdir -p "$STAGE/usr/share/applications" "$STAGE/usr/share/icons/hicolor/512x512/apps"

cp "$ROOT/installer/AppRun" "$STAGE/AppRun"
chmod +x "$STAGE/AppRun"
cp "$ROOT/scripts/install.sh" "$STAGE/install.sh"
chmod +x "$STAGE/install.sh"
cp "$ROOT/installer/lsfg-vfi-installer.desktop" "$STAGE/usr/share/applications/lsfg-vfi-installer.desktop"
# appimagetool wants a desktop file (and matching icon) at the AppDir root.
cp "$ROOT/installer/lsfg-vfi-installer.desktop" "$STAGE/lsfg-vfi-installer.desktop"
cp "$ROOT/src-tauri/icons/icon.png" "$STAGE/usr/share/icons/hicolor/512x512/apps/lsfg-vfi.png"
cp "$ROOT/src-tauri/icons/icon.png" "$STAGE/lsfg-vfi.png"

ARCH=x86_64 "$TOOL" "$STAGE" "$OUT" -u fail >/dev/null 2>&1 \
  || ARCH=x86_64 "$TOOL" "$STAGE" "$OUT"
echo "Installer AppImage: $OUT"
