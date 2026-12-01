#!/usr/bin/env bash
# Build the Windows bridge against the lsfg-vk Windows fork backend.
# Produces windows/build/bridge.exe (single-device design).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FORK="${LSFG_WIN_FORK:-$HOME/.local/share/lsfg-vfi/lsfg-vk-windows}"
VULKAN_HEADERS="${VULKAN_HEADERS:-$HOME/.local/share/lsfg-vfi/Vulkan-Headers/include}"
CXX="${CXX:-x86_64-w64-mingw32-g++}"
OUT="$ROOT/windows/build"

[ -d "$FORK/lsfg-vk-backend" ] || { echo "Windows fork not found: $FORK" >&2; exit 1; }
[ -f "$VULKAN_HEADERS/vulkan/vulkan.h" ] || { echo "Vulkan headers not found" >&2; exit 1; }

mapfile -t COMMON < <(find "$FORK/lsfg-vk-common/src" -name '*.cpp')
mapfile -t BACKEND < <(find "$FORK/lsfg-vk-backend/src" -name '*.cpp')

mkdir -p "$OUT"
"$CXX" -std=c++20 -O2 -static -static-libgcc -static-libstdc++ \
  -DVK_USE_PLATFORM_WIN32_KHR -DNOMINMAX -DWIN32_LEAN_AND_MEAN \
  -I"$VULKAN_HEADERS" \
  -I"$FORK/lsfg-vk-common/include" \
  -I"$FORK/lsfg-vk-common/thirdparty/include" \
  -I"$FORK/lsfg-vk-backend/include" \
  "$ROOT/windows/bridge-win.cpp" "${COMMON[@]}" "${BACKEND[@]}" \
  -o "$OUT/bridge.exe"
echo "Bridge: $OUT/bridge.exe"
