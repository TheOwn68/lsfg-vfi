#!/usr/bin/env bash
# One-command installer for lsfg-vfi (native CPUI GUI).
#
#   ./scripts/install.sh          install everything and build the AppImage
#   ./scripts/install.sh --check  preflight only, no changes
#
# Nothing from lsfg-vk or any proprietary DLL is bundled. This script fetches
# the lsfg-vfi source and lsfg-vk 2.1.0+, builds the Linux bridge and the
# CPUI Rust GUI, and produces an AppImage on YOUR machine. CPUI renders on
# the CPU, so no WebView2/WebKit runtime is needed.

set -euo pipefail

# Must run as the normal user: the installer uses sudo internally for package
# installs, and running as root breaks DLL detection (searches /root) and
# rustup toolchain selection (toolchain lives in the user's home).
if [ "$(id -u)" -eq 0 ]; then
  echo "ERROR: do not run this installer as root (no sudo)." >&2
  echo "It calls sudo itself for package installs. Run: bash ./install.sh" >&2
  exit 1
fi

CACHE="${XDG_DATA_HOME:-$HOME/.local/share}/lsfg-vfi"
# Resolve the newest stable release at runtime, so one downloaded installer
# keeps working across updates. LSFG_VFI_VERSION overrides it; the pinned tag
# is only a fallback when offline or GitHub is unreachable.
LSFG_VFI_VERSION="${LSFG_VFI_VERSION:-}"
if [ -z "$LSFG_VFI_VERSION" ] && command -v curl >/dev/null 2>&1; then
  LSFG_VFI_VERSION="$(
    curl -fsSL --max-time 10 \
      https://api.github.com/repos/TheOwn68/lsfg-vfi/releases/latest 2>/dev/null \
      | grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' | head -1 \
      | cut -d'"' -f4 || true
  )"
fi
if [ -z "$LSFG_VFI_VERSION" ] && command -v git >/dev/null 2>&1; then
  # Fallback when the API is unreachable or rate-limited: newest semver tag.
  LSFG_VFI_VERSION="$(
    git ls-remote --tags --refs https://github.com/TheOwn68/lsfg-vfi.git 2>/dev/null \
      | sed 's#.*refs/tags/##' \
      | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' \
      | sort -V | tail -1 || true
  )"
fi
if [ -z "$LSFG_VFI_VERSION" ]; then
  echo "ERROR: could not determine the latest lsfg-vfi release." >&2
  echo "Set it explicitly and rerun, e.g.: LSFG_VFI_VERSION=v$(date +%Y) $0" >&2
  exit 1
fi
echo "Source version: $LSFG_VFI_VERSION"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
VERSION="${LSFG_VFI_VERSION#v}"
CHECK_ONLY=0
[ "${1:-}" = "--check" ] && CHECK_ONLY=1

# Up-front download notice + confirmation, before anything is fetched:
# a first install pulls sources, the Rust toolchain/crates,
# appimagetool, and any missing system packages (roughly 200 MB+).
# Updates with a warm cache download much less.
if [ "$CHECK_ONLY" = 0 ]; then
  echo "This installer will download roughly 200 MB or more on a first"
  echo "install (lsfg-vfi + lsfg-vk sources, Rust toolchain and crates,"
  echo "appimagetool, plus any missing system packages), then build locally."
  echo "Updates with a warm cache download much less."
  if [ -t 0 ]; then
    printf "Continue? [y/N] "
    ans=""
    read -r ans || ans=""
    case "$ans" in
      y|Y|yes|YES) ;;
      *) echo "Aborted by user; nothing was downloaded."; exit 0 ;;
    esac
  else
    echo "Non-interactive run: continuing without confirmation."
  fi
fi

# Find the source root. The script ships two ways:
#   - in the repo at scripts/install.sh  → repo root is the parent folder
#   - standalone release asset          → fetch the repo into the cache
# Detect by the presence of the Makefile (what `make` actually needs) —
# a stray Makefile in a parent folder must not make us treat a random
# directory as the repo root (issue #9).
ROOT=""
if [ -f "$SCRIPT_DIR/Makefile" ]; then
  ROOT="$SCRIPT_DIR"
elif [ -f "$SCRIPT_DIR/../Makefile" ]; then
  ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
fi

if [ -z "$ROOT" ]; then
  REPO_DIR="$CACHE/lsfg-vfi"
  if [ "$CHECK_ONLY" = 1 ]; then
    echo "Standalone installer detected; full run will fetch source into $REPO_DIR"
  else
    mkdir -p "$CACHE"
    if [ -f "$REPO_DIR/Makefile" ]; then
      echo "Updating cached lsfg-vfi source to $LSFG_VFI_VERSION"
      # A tag fetched by name lands in FETCH_HEAD without creating a local
      # ref; checking out the version string would be parsed as a path.
      # The cache is script-managed (build artifacts are untracked and
      # survive), so force the checkout: local modifications to tracked
      # files (e.g. a Cargo.lock touched by a previous build) must not
      # block updating, especially when the new version deletes files.
      git -C "$REPO_DIR" fetch --depth 1 origin "$LSFG_VFI_VERSION" &&
        git -C "$REPO_DIR" checkout -f --detach FETCH_HEAD
    else
      # Missing or stale/partial clone — fetch a fresh one so `make` works.
      echo "Fetching lsfg-vfi $LSFG_VFI_VERSION into $REPO_DIR"
      rm -rf "$REPO_DIR"
      git clone --depth 1 --branch "$LSFG_VFI_VERSION" \
        https://github.com/TheOwn68/lsfg-vfi.git "$REPO_DIR"
    fi
  fi
  ROOT="$REPO_DIR"
fi

echo "Source root: $ROOT"
if [ "$CHECK_ONLY" = 0 ] && [ ! -f "$ROOT/Makefile" ]; then
  echo "ERROR: no Makefile in $ROOT — cannot build the bridge." >&2
  echo "Run the installer from an lsfg-vfi checkout, or use the standalone" >&2
  echo "release asset (install.sh) which fetches the source automatically." >&2
  exit 1
fi

LSFG_DIR="$CACHE/lsfg-vk"

ok()   { printf '  \033[32mOK\033[0m   %s\n' "$1"; }
miss() { printf '  \033[31mMISS\033[0m %s\n' "$1"; }
info() { printf '\033[1m%s\033[0m\n' "$1"; }

detect_distro() {
  [ -f /etc/os-release ] || { echo "unknown"; return; }
  . /etc/os-release
  echo "${ID:-unknown}"
}

DISTRO="$(detect_distro)"

install_pkgs() {
  local -a pkgs=("$@")
  [ ${#pkgs[@]} -eq 0 ] && return 0
  info "Installing system packages: ${pkgs[*]}"
  case "$DISTRO" in
    arch|manjaro|endeavouros)
      sudo pacman -S --needed "${pkgs[@]}"
      ;;
    debian|ubuntu|linuxmint|pop)
      sudo apt-get update -qq && sudo apt-get install -y "${pkgs[@]}"
      ;;
    fedora|rhel|centos)
      sudo dnf install -y "${pkgs[@]}"
      ;;
    *)
      echo "Unsupported distro '$DISTRO'. Install these manually: ${pkgs[*]}"
      return 1
      ;;
  esac
}

have() { command -v "$1" >/dev/null 2>&1; }

# Mirror the app's VA-API probe: init a device on a render node and
# hwupload one frame. Needs ffmpeg; returns false until it exists.
vaapi_works() {
  have ffmpeg || return 1
  local dev=""
  for d in /dev/dri/renderD*; do
    [ -e "$d" ] && { dev="$d"; break; }
  done
  [ -n "$dev" ] || return 1
  ffmpeg -v error -init_hw_device "vaapi=va:$dev" \
    -f lavfi -i "color=c=black:s=1920x1080:r=1" -frames:v 1 \
    -vf "format=nv12,hwupload" -f null - >/dev/null 2>&1
}

# VA-API driver packages for this distro/GPU vendor, one per line.
vaapi_packages() {
  local vendor=""
  local vf
  for vf in /sys/class/drm/card*/device/vendor; do
    [ -r "$vf" ] || continue
    case "$(cat "$vf" 2>/dev/null)" in
      0x8086) vendor="intel"; break ;;
      0x1002) vendor="amd"; break ;;
      0x10de) vendor="nvidia"; break ;;
    esac
  done
  if [ -z "$vendor" ] && have lspci; then
    local line
    line="$(lspci -nn 2>/dev/null | grep -iE 'VGA|3D|Display' | head -1 | tr '[:upper:]' '[:lower:]')"
    case "$line" in
      *intel*) vendor="intel" ;;
      *amd*|*advanced\ micro*|*ati*) vendor="amd" ;;
      *nvidia*) vendor="nvidia" ;;
    esac
  fi
  case "$DISTRO" in
    arch|manjaro|endeavouros)
      echo libva; echo libva-utils
      case "$vendor" in
        amd) echo mesa ;;
        nvidia) echo libva-nvidia-driver ;;
        *) echo intel-media-driver ;;
      esac
      ;;
    debian|ubuntu|linuxmint|pop)
      echo libva2; echo libva-utils
      case "$vendor" in
        amd) echo mesa-va-drivers ;;
        nvidia) echo libva-nvidia-driver ;;
        *) echo intel-media-va-driver ;;
      esac
      ;;
    fedora|rhel|centos)
      echo libva; echo libva-utils
      case "$vendor" in
        amd) echo mesa-va-drivers ;;
        nvidia) echo libva-nvidia-driver ;;
        *) echo intel-media-driver ;;
      esac
      ;;
  esac
}

check_deps() {
  local -a missing=()
  info "Preflight check ($DISTRO)"

  for tool in g++ pkg-config ffmpeg ffprobe git cargo; do
    if have "$tool"; then ok "$tool"; else miss "$tool"; missing+=("$tool"); fi
  done
  if have clang++; then ok "clang++ (fast bridge build)"; else echo "  note clang++ not found; g++ will be used (about 2 minutes)"; fi
  local vk_libs
  vk_libs="$(ldconfig -p 2>/dev/null || true)"
  if grep -q 'libvulkan\.so' <<<"$vk_libs"; then
    ok "vulkan loader"
  else
    miss "vulkan loader"; missing+=("vulkan-loader")
  fi

  # VA-API is optional (GPU encode/decode/upscale). Missing VA-API
  # never fails the install; the user is offered the driver below.
  local vaapi_ok=1
  if vaapi_works; then
    ok "VA-API"
  else
    miss "VA-API (optional)"
    vaapi_ok=0
  fi

  if [ ${#missing[@]} -eq 0 ] && [ "$vaapi_ok" = 1 ]; then
    echo "All dependencies present."
    return 0
  fi

  if [ ${#missing[@]} -gt 0 ]; then
    echo "Missing: ${missing[*]}"
  fi
  if [ "$CHECK_ONLY" = 1 ]; then
    [ ${#missing[@]} -gt 0 ] && return 1 || return 0
  fi

  local -a sys_pkgs=()
  case "$DISTRO" in
    arch|manjaro|endeavouros)
      # cargo is installed via rustup below.
      for p in "${missing[@]}"; do
        case "$p" in
          vulkan-loader)  sys_pkgs+=(vulkan-loader vulkan-headers) ;;
          g++|pkg-config|ffmpeg|ffprobe|git) : ;; # mapped below
          *) sys_pkgs+=("$p") ;;
        esac
      done
      have g++       || sys_pkgs+=(gcc)
      have pkg-config || sys_pkgs+=(pkgconf)
      have ffmpeg    || sys_pkgs+=(ffmpeg)
      have ffprobe   || sys_pkgs+=(ffmpeg)
      have git       || sys_pkgs+=(git)
      ;;
    debian|ubuntu|linuxmint|pop)
      for p in "${missing[@]}"; do
        case "$p" in
          vulkan-loader)  sys_pkgs+=(libvulkan-dev) ;;
          g++)            sys_pkgs+=(g++) ;;
          pkg-config)     sys_pkgs+=(pkg-config) ;;
          ffmpeg|ffprobe) sys_pkgs+=(ffmpeg) ;;
          git)            sys_pkgs+=(git) ;;
        esac
      done
      ;;
    fedora|rhel|centos)
      for p in "${missing[@]}"; do
        case "$p" in
          vulkan-loader)  sys_pkgs+=(vulkan-loader-devel vulkan-headers) ;;
          g++)            sys_pkgs+=(gcc-c++) ;;
          pkg-config)     sys_pkgs+=(pkgconf-pkg-config) ;;
          ffmpeg|ffprobe) sys_pkgs+=(ffmpeg) ;;
          git)            sys_pkgs+=(git) ;;
        esac
      done
      ;;
  esac

  if [ ${#sys_pkgs[@]} -gt 0 ]; then
    # de-dupe
    local -a uniq=()
    for p in "${sys_pkgs[@]}"; do
      case " ${uniq[*]} " in *" $p "*) ;; *) uniq+=("$p") ;; esac
    done
    install_pkgs "${uniq[@]}"
  fi

  if ! have cargo; then
    info "Installing rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    # shellcheck disable=SC1091
    source "$HOME/.cargo/env" || true
  fi

  # Optional VA-API driver install (y/n). Re-probe first: ffmpeg may
  # have just been installed above.
  if [ "$vaapi_ok" = 0 ] && vaapi_works; then
    ok "VA-API"
    vaapi_ok=1
  fi
  if [ "$vaapi_ok" = 0 ]; then
    echo "Note: VA-API is unavailable; GPU encode/decode/upscale will be"
    echo "disabled and encoding will fall back to the CPU. Frame generation"
    echo "itself does not need VA-API."
    if [ -t 0 ]; then
      local ans=""
      printf "Install the VA-API driver for your GPU now? [y/N] "
      read -r ans || ans=""
      case "$ans" in
        y|Y|yes|YES)
          local -a va_pkgs=()
          mapfile -t va_pkgs < <(vaapi_packages)
          if [ ${#va_pkgs[@]} -gt 0 ]; then
            install_pkgs "${va_pkgs[@]}" || echo "WARNING: VA-API driver install failed; continuing without VA-API."
            if vaapi_works; then
              ok "VA-API"
            else
              echo "note: VA-API still unavailable (driver may need a re-login, or no driver supports this GPU)."
            fi
          else
            echo "note: no VA-API packages known for distro '$DISTRO'; install your GPU's VA-API driver manually."
          fi
          ;;
        *)
          echo "Skipping VA-API driver install."
          ;;
      esac
    else
      echo "Non-interactive run: skipping VA-API driver install."
      echo "Install your GPU's VA-API driver manually if you want GPU encode."
    fi
  fi
}

check_deps

if [ "$CHECK_ONLY" = 1 ]; then
  exit 0
fi

# --- lsfg-vk source -------------------------------------------------------
info "Preparing lsfg-vk source"
if [ -n "${LSFG_SRC:-}" ] && [ -d "$LSFG_SRC/lsfg-vk-pipeline" ]; then
  SRC="$LSFG_SRC"
elif [ -d "$LSFG_DIR/lsfg-vk-pipeline" ]; then
  SRC="$LSFG_DIR"
  # A dirty cache can block `git pull --ff-only` and leave an old 2.0 tree.
  # If the cached source lacks the 2.1.0 Model API, back it up and reclone.
  if ! git -C "$LSFG_DIR" pull --ff-only >/dev/null 2>&1; then
    if grep -q "enum class .*Model" \
        "$SRC/lsfg-vk-pipeline/include/lsfg-vk/lsfgvk.hpp" 2>/dev/null; then
      echo "WARNING: could not update lsfg-vk in $LSFG_DIR (local changes?),"
      echo "         but the cached copy is already 2.1.0+; continuing."
    else
      BACKUP="${LSFG_DIR}.dirty-$(date +%Y%m%d-%H%M%S)"
      echo "Cached lsfg-vk is stale/dirty; backing it up to $BACKUP"
      mv "$LSFG_DIR" "$BACKUP"
      echo "Cloning fresh lsfg-vk (CC-BY-NC-ND-4.0) into $LSFG_DIR"
      if ! git clone --depth 1 https://git.lsfg-vk.dev/lsfg-vk.git "$LSFG_DIR"; then
        echo "ERROR: could not fetch lsfg-vk; restoring your cached copy." >&2
        rm -rf "$LSFG_DIR"
        mv "$BACKUP" "$LSFG_DIR"
        exit 1
      fi
      SRC="$LSFG_DIR"
    fi
  fi
else
  mkdir -p "$CACHE"
  echo "Cloning lsfg-vk (CC-BY-NC-ND-4.0) into $LSFG_DIR"
  git clone --depth 1 https://git.lsfg-vk.dev/lsfg-vk.git "$LSFG_DIR"
  SRC="$LSFG_DIR"
fi

# lsfg-vk upstream keeps sources under src/; build script expects the dir
# containing lsfg-vk-pipeline/, so locate it if needed.
if [ ! -d "$SRC/lsfg-vk-pipeline" ] && [ -d "$SRC/src/lsfg-vk-pipeline" ]; then
  SRC="$SRC/src"
fi
# The bridge uses the LSFG 4.0 model API from lsfg-vk 2.1.0+. Catch an old or
# half-updated tree here instead of failing later inside the C++ compile.
if ! grep -q "enum class .*Model" "$SRC/lsfg-vk-pipeline/include/lsfg-vk/lsfgvk.hpp" 2>/dev/null; then
  echo "ERROR: lsfg-vk source at $SRC is older than 2.1.0 (no LSFG Model API)." >&2
  echo "       Update it: git -C \"$SRC\" pull --ff-only" >&2
  echo "       or point at a clean checkout: LSFG_SRC=/path/to/lsfg-vk $0" >&2
  exit 1
fi
ok "source: $SRC"

# --- DLL ------------------------------------------------------------------
DLL=""
if [ -n "${LSFG_DLL:-}" ] && [ -f "$LSFG_DLL" ]; then
  DLL="$LSFG_DLL"
fi
if [ -z "$DLL" ]; then
for candidate in \
  "$HOME/.local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll" \
  "$HOME/.steam/steam/steamapps/common/Lossless Scaling/lsfg-vk.dll" \
  "$HOME/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll" \
  "$HOME/.var/app/com.valvesoftware.Steam/data/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll" \
  "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll" \
  "/opt/Steam/steamapps/common/Lossless Scaling/lsfg-vk.dll"; do
  [ -f "$candidate" ] && { DLL="$candidate"; break; }
done
fi

# Last resort: look anywhere in likely roots (bounded depth).
if [ -z "$DLL" ]; then
  found="$(find "$HOME" /opt /usr/local /games /srv -maxdepth 7 -type f -name 'lsfg-vk.dll' -print -quit 2>/dev/null || true)"
  [ -n "$found" ] && DLL="$found"
fi
# Detect the v1 DLL so the error can be specific.
V1_DLL=""
if [ -z "$DLL" ]; then
  V1_DLL="$(find "$HOME" -maxdepth 7 -type f -name 'Lossless.dll' -print -quit 2>/dev/null || true)"
fi
if [ -z "$DLL" ] && [ -f "$HOME/.config/lsfg-vk/conf.toml" ]; then
  configured="$(sed -n 's/^[[:space:]]*dll[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$HOME/.config/lsfg-vk/conf.toml" | head -1)"
  # v1 configs point at Lossless.dll; v2 needs lsfg-vk.dll in the same dir.
  if [ "$(basename "$configured")" = "lsfg-vk.dll" ]; then
    DLL="$configured"
  else
    [ -f "$(dirname "$configured")/lsfg-vk.dll" ] && DLL="$(dirname "$configured")/lsfg-vk.dll"
  fi
fi
if [ -z "$DLL" ] || [ ! -f "$DLL" ]; then
  echo
  echo "lsfg-vk.dll not found. Install Lossless Scaling from Steam, then"
  echo "re-run with: LSFG_DLL=/path/to/lsfg-vk.dll $0"
  echo "Continuing without it (you can set it in the GUI later)."
else
  ok "DLL: $DLL"
fi

# --- native CPUI build ----------------------------------------------------
cd "$ROOT"
info "Building bridge"
# A bridge built from a different lsfg-vfi version can reject newer GUI
# arguments (e.g. older bridges die on --bit-depth, issue #19). Force a
# rebuild whenever the version stamp doesn't match this install.
if [ -f "$ROOT/build/bridge" ] && [ "$(cat "$ROOT/build/.lsfg-vfi-version" 2>/dev/null)" != "$VERSION" ]; then
  echo "Bridge was built from a different lsfg-vfi version; rebuilding."
  rm -f "$ROOT/build/bridge"
fi
# lsfg-vk 2.1.0's LSFG 4.0 signature exceeds the default constexpr limits.
# Clang is faster; GCC needs a much larger ops limit (~2 min).
if have clang++; then
  make LSFG_SRC="$SRC" CXX=clang++ \
    CXXFLAGS="-std=c++20 -O2 -fconstexpr-steps=200000000"
else
  make LSFG_SRC="$SRC" CXXFLAGS="-std=c++20 -O2 -fconstexpr-ops-limit=4000000000"
fi
mkdir -p "$ROOT/build"
echo "$VERSION" > "$ROOT/build/.lsfg-vfi-version"

info "Building CPUI GUI"
(cd "$ROOT/cpui" && cargo build --release)

info "Packaging AppImage"
TOOL_DIR="$CACHE/tools"
mkdir -p "$TOOL_DIR"
case "$(uname -m)" in
  x86_64|amd64)  TOOL_ARCH="x86_64" ;;
  aarch64|arm64) TOOL_ARCH="aarch64" ;;
  armv7l|armhf)  TOOL_ARCH="armhf" ;;
  i686|i386)     TOOL_ARCH="i686" ;;
  *) echo "ERROR: unsupported architecture $(uname -m) for AppImage packaging." >&2; exit 1 ;;
esac
TOOL="$TOOL_DIR/appimagetool-${TOOL_ARCH}.AppImage"
if [ ! -x "$TOOL" ]; then
  TOOL_URL="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${TOOL_ARCH}.AppImage"
  TOOL_TMP="${TOOL}.tmp.$$"
  info "Downloading appimagetool ($TOOL_ARCH) to $TOOL"
  curl -fsSL --http1.1 --retry 3 -o "$TOOL_TMP" "$TOOL_URL"
  # AppImage runtimes are ELF binaries; reject partial or HTML responses.
  if ! head -c 4 "$TOOL_TMP" | grep -q $'\x7fELF'; then
    rm -f "$TOOL_TMP"
    echo "ERROR: downloaded appimagetool is not an ELF executable: $TOOL_URL" >&2
    exit 1
  fi
  chmod +x "$TOOL_TMP"
  mv -f "$TOOL_TMP" "$TOOL"
fi

APPDIR="$ROOT/dist-appimage/AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications"
cp "$ROOT/cpui/target/release/lsfg-vfi-cpui" "$APPDIR/usr/bin/lsfg-vfi-cpui"
cp "$ROOT/build/bridge" "$APPDIR/usr/bin/bridge"
chmod +x "$APPDIR/usr/bin/lsfg-vfi-cpui" "$APPDIR/usr/bin/bridge"
ICONS="$ROOT/assets/icons"
for sz in 32 128 256 512; do
  case "$sz" in
    32)  src_icon="$ICONS/32x32.png" ;;
    128) src_icon="$ICONS/128x128.png" ;;
    256) src_icon="$ICONS/128x128@2x.png" ;;
    512) src_icon="$ICONS/icon.png" ;;
  esac
  [ -f "$src_icon" ] || continue
  mkdir -p "$APPDIR/usr/share/icons/hicolor/${sz}x${sz}/apps"
  cp "$src_icon" "$APPDIR/usr/share/icons/hicolor/${sz}x${sz}/apps/lsfg-vfi.png"
done
[ -f "$ICONS/icon.png" ] && cp "$ICONS/icon.png" "$APPDIR/lsfg-vfi.png"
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
cp "$ROOT/LICENSE" "$APPDIR/usr/share/licenses/lsfg-vfi/LICENSE"
mkdir -p "$ROOT/dist-appimage"
APP="$ROOT/dist-appimage/lsfg-vfi-cpui-${VERSION}-x86_64.AppImage"
APPIMAGE_EXTRACT_AND_RUN=1 "$TOOL" --appimage-extract-and-run "$APPDIR" "$APP"
if [ ! -f "$APP" ]; then
  echo "AppImage was not produced." >&2
  exit 1
fi
chmod +x "$APP"

# --- install locally ------------------------------------------------------
mkdir -p "$HOME/.local/bin"
cp "$APP" "$HOME/.local/bin/lsfg-vfi.AppImage"
chmod +x "$HOME/.local/bin/lsfg-vfi.AppImage"
mkdir -p "$HOME/.local/share/applications"
# Install the app icons into the user's theme so the desktop entry displays.
for sz in 32 128 256 512; do
  case "$sz" in
    32)  src_icon="$ICONS/32x32.png" ;;
    128) src_icon="$ICONS/128x128.png" ;;
    256) src_icon="$ICONS/128x128@2x.png" ;;
    512) src_icon="$ICONS/icon.png" ;;
  esac
  [ -f "$src_icon" ] || continue
  mkdir -p "$HOME/.local/share/icons/hicolor/${sz}x${sz}/apps"
  cp "$src_icon" "$HOME/.local/share/icons/hicolor/${sz}x${sz}/apps/lsfg-vfi.png"
done
gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
cat > "$HOME/.local/share/applications/io.github.theown68.lsfg-vfi.desktop" <<DESKTOP
[Desktop Entry]
Name=lsfg-vfi
Comment=Fast video frame interpolation
Exec=$HOME/.local/bin/lsfg-vfi.AppImage --appimage-extract-and-run
Icon=lsfg-vfi
Type=Application
Terminal=false
Categories=AudioVideo;
DESKTOP
update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true

echo
info "Done"
echo "  AppImage : $HOME/.local/bin/lsfg-vfi.AppImage"
echo "  App menu : lsfg-vfi"
echo "  Launch   : $HOME/.local/bin/lsfg-vfi.AppImage"
echo
echo "If the DLL was not found, paste its path into the DLL field in the app."
