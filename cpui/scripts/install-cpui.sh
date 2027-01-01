#!/usr/bin/env bash
# Installer for the CPUI build of lsfg-vfi (Linux x86_64 AppImage).
#
#   ./scripts/install-cpui.sh             install the prebuilt AppImage
#   ./scripts/install-cpui.sh --check     preflight only, no changes
#   ./scripts/install-cpui.sh --build     build from source, then install
#
# The AppImage bundles the CPUI GUI and the Linux bridge. It does NOT
# bundle FFmpeg, Vulkan drivers, or the proprietary lsfg-vk.dll — those
# are detected on your system at runtime.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APPIMAGE_NAME="lsfg-vfi-cpui-1.5.0-x86_64.AppImage"
DEST_BIN="${XDG_DATA_HOME:-$HOME/.local/share}/lsfg-vfi"
DEST_APP="$DEST_BIN/$APPIMAGE_NAME"
DEST_DESKTOP="${XDG_DATA_HOME:-$HOME/.local/share}/applications/io.github.theown68.lsfg-vfi.desktop"
MODE="${1:---install}"

have() { command -v "$1" >/dev/null 2>&1; }
ok() { echo "  ok   $1"; }
miss() { echo "  MISS $1"; }

check_deps() {
    echo "Checking runtime dependencies..."
    have ffmpeg && ok ffmpeg || miss "ffmpeg (install your distro ffmpeg package)"
    have ffprobe && ok ffprobe || miss "ffprobe (usually shipped with ffmpeg)"
    have vulkaninfo && ok vulkaninfo || echo "  warn vulkaninfo not found (optional; install vulkan-tools for GPU checks)"
    if ls /usr/share/vulkan/icd.d/*rusticl* >/dev/null 2>&1 || ls ~/.local/share/vulkan/icd.d/* >/dev/null 2>&1; then
        ok "Vulkan ICD present"
    else
        echo "  warn no user Vulkan ICD found (Mesa/rusticl usually system-wide)"
    fi
    if [ -f "$HOME/.local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll" ]; then
        ok "lsfg-vk.dll found in Steam library"
    else
        echo "  warn lsfg-vk.dll not auto-detected; set its path in Advanced settings"
    fi
}

find_appimage() {
    # NOTE: $APPIMAGE is set by outer AppImage runtimes to their own path;
    # use LSFG_APPIMAGE for an explicit override instead.
    if [ -n "${LSFG_APPIMAGE:-}" ] && [ -f "$LSFG_APPIMAGE" ]; then
        echo "$LSFG_APPIMAGE"
        return
    fi
    for cand in \
        "$ROOT/dist-appimage/$APPIMAGE_NAME" \
        "$ROOT/$APPIMAGE_NAME" \
        "$HOME/Downloads/$APPIMAGE_NAME"; do
        if [ -f "$cand" ]; then
            echo "$cand"
            return
        fi
    done
}

install_appimage() {
    local src="$1"
    mkdir -p "$DEST_BIN" "$(dirname "$DEST_DESKTOP")"
    cp "$src" "$DEST_APP"
    chmod +x "$DEST_APP"
    cat > "$DEST_DESKTOP" <<EOF
[Desktop Entry]
Type=Application
Name=lsfg-vfi
GenericName=Video frame interpolation
Comment=Fast video frame interpolation using lsfg-vk (CPUI build)
Exec=$DEST_APP
Icon=lsfg-vfi
Terminal=false
Categories=AudioVideo;
EOF
    echo "Installed: $DEST_APP"
    echo "Desktop entry: $DEST_DESKTOP"
    echo "Launch with: $DEST_APP   (or from your app menu: lsfg-vfi)"
}

if [ "$MODE" = "--check" ]; then
    check_deps
    SRC="$(find_appimage || true)"
    if [ -n "$SRC" ]; then
        ok "AppImage found: $SRC"
    else
        miss "AppImage not found (build with --build or pass LSFG_APPIMAGE=/path)"
    fi
    exit 0
fi

if [ "$MODE" = "--build" ]; then
    echo "Building CPUI app from source..."
    (cd "$ROOT" && cargo build --release)
    BRIDGE_SRC="${LSFG_BRIDGE:-$ROOT/../lsfg-vfi/build/bridge}"
    if [ ! -x "$BRIDGE_SRC" ]; then
        echo "ERROR: Linux bridge not found at $BRIDGE_SRC" >&2
        echo "Build lsfg-vfi first (../lsfg-vfi make) or set LSFG_BRIDGE=/path/to/bridge" >&2
        exit 1
    fi
    TOOL="$(command -v appimagetool || true)"
    if [ -z "$TOOL" ] && [ -x "${XDG_DATA_HOME:-$HOME/.local/share}/lsfg-vfi/tools/appimagetool-x86_64.AppImage" ]; then
        TOOL="${XDG_DATA_HOME:-$HOME/.local/share}/lsfg-vfi/tools/appimagetool-x86_64.AppImage"
    fi
    if [ -z "$TOOL" ]; then
        TOOL="/tmp/opencode/appimagetool-x86_64.AppImage"
    fi
    if [ ! -x "$TOOL" ]; then
        echo "ERROR: appimagetool not found. Download it to ~/.local/share/lsfg-vfi/tools/appimagetool-x86_64.AppImage" >&2
        exit 1
    fi
    APPDIR="$ROOT/dist-appimage/AppDir"
    rm -rf "$APPDIR"
    mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" \
        "$APPDIR/usr/share/icons/hicolor/128x128/apps"
    cp "$ROOT/target/release/lsfg-vfi-cpui" "$APPDIR/usr/bin/lsfg-vfi-cpui"
    cp "$BRIDGE_SRC" "$APPDIR/usr/bin/bridge"
    chmod +x "$APPDIR/usr/bin/lsfg-vfi-cpui" "$APPDIR/usr/bin/bridge"
    ICON_SRC="$ROOT/../lsfg-vfi/assets/icons/128x128.png"
    [ -f "$ICON_SRC" ] && cp "$ICON_SRC" "$APPDIR/lsfg-vfi.png" \
        && cp "$ICON_SRC" "$APPDIR/usr/share/icons/hicolor/128x128/apps/lsfg-vfi.png"
    for sz in 32 256 512; do
        case "$sz" in
            32)  src_icon="$ROOT/../lsfg-vfi/assets/icons/32x32.png" ;;
            256) src_icon="$ROOT/../lsfg-vfi/assets/icons/128x128@2x.png" ;;
            512) src_icon="$ROOT/../lsfg-vfi/assets/icons/icon.png" ;;
        esac
        [ -f "$src_icon" ] && mkdir -p "$APPDIR/usr/share/icons/hicolor/${sz}x${sz}/apps" \
            && cp "$src_icon" "$APPDIR/usr/share/icons/hicolor/${sz}x${sz}/apps/lsfg-vfi.png"
    done
    printf '#!/bin/sh\nif [ -n "$WAYLAND_DISPLAY" ]; then exec env -u WAYLAND_DISPLAY WINIT_UNIX_BACKEND=x11 LSFG_FORCE_X11=1 "$(dirname "$0")/usr/bin/lsfg-vfi-cpui" "$@"; fi\nexec "$(dirname "$0")/usr/bin/lsfg-vfi-cpui" "$@"\n' > "$APPDIR/AppRun"
    chmod +x "$APPDIR/AppRun"
    printf '[Desktop Entry]\nType=Application\nName=lsfg-vfi\nGenericName=Video frame interpolation\nComment=Fast video frame interpolation using lsfg-vk\nExec=lsfg-vfi-cpui\nIcon=lsfg-vfi\nTerminal=false\nCategories=AudioVideo;\n' \
        > "$APPDIR/io.github.theown68.lsfg-vfi.desktop"
    cp "$APPDIR/io.github.theown68.lsfg-vfi.desktop" "$APPDIR/usr/share/applications/io.github.theown68.lsfg-vfi.desktop"
    mkdir -p "$APPDIR/usr/share/metainfo"
    cat > "$APPDIR/usr/share/metainfo/io.github.theown68.lsfg-vfi.appdata.xml" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<component type="desktop-application">
  <id>io.github.theown68.lsfg-vfi</id>
  <name>lsfg-vfi</name>
  <summary>Fast video frame interpolation using lsfg-vk</summary>
  <description>
    <p>Fast video frame interpolation for your own videos using the Lossless Scaling frame generation engine (lsfg-vk) via Vulkan. Decode, generate intermediate frames, and encode — all on the GPU where it matters, with a native desktop GUI.</p>
  </description>
  <metadata_license>CC0-1.0</metadata_license>
  <project_license>GPL-3.0-or-later</project_license>
  <developer id="io.github.theown68"><name>TheOwn68</name></developer>
  <url type="homepage">https://github.com/TheOwn68/lsfg-vfi</url>
  <launchable type="desktop-id">io.github.theown68.lsfg-vfi.desktop</launchable>
  <provides><binary>lsfg-vfi-cpui</binary></provides>
  <content_rating type="oars-1.1"/>
</component>
EOF
    mkdir -p "$APPDIR/usr/share/licenses/lsfg-vfi"
    cp "$ROOT/../lsfg-vfi/LICENSE" "$APPDIR/usr/share/licenses/lsfg-vfi/LICENSE" 2>/dev/null || true
    mkdir -p "$ROOT/dist-appimage"
    APPIMAGE_EXTRACT_AND_RUN=1 "$TOOL" "$APPDIR" "$ROOT/dist-appimage/$APPIMAGE_NAME"
fi

check_deps
SRC="$(find_appimage || true)"
if [ -z "$SRC" ]; then
    echo "ERROR: no AppImage found. Build one with --build or set LSFG_APPIMAGE=/path/to/AppImage" >&2
    exit 1
fi
case "$SRC" in
    *lsfg-vfi-cpui*.AppImage) ;;
    *)
        echo "ERROR: AppImage candidate does not look like lsfg-vfi-cpui: $SRC" >&2
        exit 1
        ;;
esac
install_appimage "$SRC"
