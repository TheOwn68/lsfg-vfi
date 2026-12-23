# lsfg-vfi

Fast video frame interpolation using your own [lsfg-vk](https://git.lsfg-vk.dev/lsfg-vk) engine. Decode video → generate frames with lsfg → encode with VA-API. No neural network, no minutes-long waits for short clips.

A thin bridge plus a clean desktop GUI. The GUI and orchestration are TypeScript (Bun); a small C++ bridge talks to lsfg-vk's pipeline API: the only part that must be C++, since that API has no C ABI.

**Verified on:** Intel UHD 620 (Gen 9) running Linux with Mesa iHD + Vulkan 1.3 + VA-API — 10-minute 480p clip at 2× completed in 2.6 minutes at a sustained ~123 fps. Other Intel Gen 9+ iGPUs should work. AMD with a software Vulkan layer, and pre-Gen-9 Intel GPUs (Bay Trail HD 400, HD 4000) are not supported.

**Vulkan:** minimum **1.2** (timeline semaphores + external memory/semaphore sharing) — **not tested**. Vulkan **1.3** works via the staging-buffer copy fallback; **1.4 is recommended** for direct `hostImageCopy`. `VK_KHR_external_semaphore_fd` is required to import lsfg's sync semaphore; some experimental 1.1 drivers do not expose it.

**lsfg-vk 1.x and 2.0 are both supported.** The bridge adapts to the 2.0 API (raw file-descriptor fields and no `Context::readback`), so the AUR 2.0 build works without pinning an older source tree.

**Completely local.** The app runs entirely on your machine — no account, no telemetry, no uploads. Your videos, generated frames and settings never leave your computer; the app makes no outbound network requests. The optional one-command installer does fetch source and packages from GitHub and your distro's repositories.

**Nothing from lsfg-vk is bundled.** You supply:

- your `lsfg-vk.dll` (from your own copy of Lossless Scaling)
- your lsfg-vk source tree (build-time only)
- FFmpeg with VA-API support

## Windows

A Windows build is available as a release asset: `lsfg-vfi-cpui-windows-x86_64.zip`.

You need:

- Windows 10 or 11 with a Vulkan 1.2+ GPU (1.2 not tested; 1.4 recommended; tested on Intel UHD 620 with a 1.3 driver). Update your Intel/AMD/NVIDIA GPU driver if Vulkan probes fail.
- `ffmpeg.exe` and `ffprobe.exe` in your PATH

No WebView2 runtime is needed: the GUI is native CPUI and renders on the CPU.

To install FFmpeg if it is missing:

```powershell
winget install --id Gyan.FFmpeg -e
```

Then reopen your terminal so PATH updates. The `install.exe` release asset also installs FFmpeg for you.

Unzip the release zip anywhere, keep `lsfg-vfi-cpui.exe` and `bridge.exe` together, and run `lsfg-vfi-cpui.exe`.

Point the DLL field at your own **Lossless.dll** (from Lossless Scaling). The Windows bridge uses the lsfg-vk Windows fork's single-device Vulkan path and reads shaders from `Lossless.dll`; `lsfg-vk.dll` is not used on Windows.

Windows interpolation ran at roughly 40 fps on a 852×480 2× test clip; upscale-only is faster. VA-API is Linux-only, so encoding uses software x264 with an ultrafast preset

⚠️ The Windows bridge is derived from the GPL-3.0 lsfg-vk Windows fork. The zip includes the GPL license and a `SOURCE` folder with our bridge source and the patched fork files; the rest of the fork source is at <https://github.com/56TR/lsfg-vk-windows>.

## macOS beta

A macOS build is available as a **beta** release asset:
`lsfg-vfi-1.4.1-macos-x86_64-beta.zip` (Intel, tested) and
`lsfg-vfi-1.4.1-macos-arm64-UNTESTED-beta.zip` (Apple Silicon, **not tested** —
no Apple Silicon hardware was available during development).

Verified on an Intel Mac (MacBookPro15,2, Intel UHD Graphics 620, MoltenVK 1.4.2, macOS 26.7.3): a 240-frame 852×480 clip interpolated to 480 frames and encoded to H.264. Apple Silicon support is unverified.

You need:

- macOS 11 or later
- Homebrew, then the Vulkan runtime, MoltenVK, and FFmpeg:

```bash
brew install vulkan-loader molten-vk ffmpeg
```

- Your own **Lossless.dll** from Lossless Scaling (not bundled). The macOS bridge uses the GPL lsfg-vk Windows-fork backend and reads shaders from `Lossless.dll`; the v2 `lsfg-vk.dll` is not used here.

Install:

1. Download and unzip the macOS beta zip.
2. Move `lsfg-vfi.app` to `/Applications` or `~/Applications`.
3. The build is unsigned, so clear quarantine if Gatekeeper blocks launch:

```bash
xattr -dr com.apple.quarantine /Applications/lsfg-vfi.app
open /Applications/lsfg-vfi.app
```

4. In the app, set **Advanced settings → lsfg-vk.dll** to the full path of your `Lossless.dll`. The field label is shared with other platforms; on macOS it expects `Lossless.dll`.
5. Pick a video and run Generate. Encoding uses VideoToolbox (`h264_videotoolbox`, with software fallback).

⚠️ This is a beta: **not all features were tested on macOS**. Scene detection, audio muxing and other advanced options verified only in limited bridge tests — report anything broken.

⚠️ The macOS app bundle links the Homebrew Vulkan loader and finds FFmpeg via PATH or standard Homebrew locations. The zip includes the GPL license, beta notes, and a `SOURCE` folder with the macOS bridge source and the vendored GPL fork backend sources used to build it.

## Native CPUI build (Linux and Windows)

A native Rust GUI port lives in [`cpui/`](cpui/README.md), built on
[CPUI](https://github.com/DEEIX-AI/cpui) instead of Tauri/WebView. It renders on the
CPU, so it needs no WebView runtime.

- Linux: run the `install.sh` release asset to build and install locally (tested on Intel UHD 620 with VA-API). No prebuilt Linux binary is distributed, since the Linux bridge links the CC-BY-NC-ND lsfg-vk pipeline.
- Windows: `lsfg-vfi-cpui-windows-x86_64.zip` release asset (tested on Windows 10, software x264).
- The Model selector offers LSFG **3.1** (default) and **4.0**. 4.0 needs lsfg-vk 2.1.0+
  and LSFG 4 shaders in the DLL, has no performance mode, and is disabled on Windows.
- You still supply your own `lsfg-vk.dll` (Linux) or `Lossless.dll` (Windows).

## Getting the lsfg-vk DLL

lsfg-vfi does not include `lsfg-vk.dll`. You get it from your own copy of **Lossless Scaling** on Steam — it ships on a beta branch, not the default one:

1. In Steam, open your Library and right-click **Lossless Scaling** → **Properties**.
2. Open **Game Versions & Betas** (labelled **Betas** in some Steam versions).
3. In the beta dropdown, select **lsfg-vk** and let Steam download the update.
4. Find the DLL at `~/.steam/steam/steamapps/common/Lossless Scaling/lsfg-vk.dll` (also check `~/.local/share/Steam/...`; Flatpak Steam uses `~/.var/app/com.valvesoftware.Steam/data/Steam/...`).

`install.sh` auto-detects these paths. If yours is elsewhere, run `LSFG_DLL=/path/to/lsfg-vk.dll ./scripts/install.sh`, or paste the path into the DLL field in the app. You still need the lsfg-vk **source tree** at build time (`LSFG_SRC=/path/to/lsfg-vk/src`).

⚠️ This requires owning Lossless Scaling on Steam. Beta branch names can change with Steam updates.

## Requirements

- FFmpeg + ffprobe with `h264_vaapi`
- Vulkan 1.3+ + Vulkan-Hpp (headers vendored, patched for header version >= 350)
- G++ with C++20 + LTO, plus webkit2gtk-4.1 (Tauri)
- Bun and Node package manager for the Tauri CLI
- Rust toolchain (for the native app)
- lsfg-vk source tree and `lsfg-vk.dll` (from your own Lossless Scaling install)

### Install requirements by distro

**Arch / Manjaro / EndeavourOS**

```bash
sudo pacman -S --needed base-devel gcc pkgconf git ffmpeg \
  vulkan-headers vulkan-loader webkit2gtk-4.1
curl -fsSL https://bun.sh/install | bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

**Debian / Ubuntu / Linux Mint / Pop!_OS**

```bash
sudo apt-get update
sudo apt-get install -y build-essential g++ pkg-config git ffmpeg libvulkan-dev \
  libwebkit2gtk-4.1-dev curl
curl -fsSL https://bun.sh/install | bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

**Fedora / RHEL / CentOS**

`ffmpeg` lives in RPM Fusion on Fedora. Enable it first:

```bash
sudo dnf install -y "https://download1.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm"
```

Then:

```bash
sudo dnf install -y gcc-c++ pkgconf-pkg-config git ffmpeg \
  vulkan-loader-devel vulkan-headers webkit2gtk4.1-devel curl
curl -fsSL https://bun.sh/install | bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

Then verify with:

```bash
./scripts/install.sh --check
```

## One-command install

```bash
./scripts/install.sh
```

This runs the preflight check, installs missing packages, clones lsfg-vk into
a local cache, builds the bridge, builds the AppImage, and installs it to
`~/.local/bin/lsfg-vfi.AppImage` with a desktop entry. It needs your
`lsfg-vk.dll`: set `LSFG_DLL=/path/to/lsfg-vk.dll` if auto-detection fails,
or paste the path into the app later.

## Build

Install JS deps and point the build at your lsfg-vk source:

```bash
bun install
export LSFG_SRC=/path/to/lsfg-vk/src   # dir containing lsfg-vk-pipeline/
make
```

The build compiles lsfg-vk's pipeline from source because the shipped `liblsfg-vk-pipeline.a` is an LTO-only archive that may not link on every toolchain.

## Native desktop app

```bash
./scripts/build-app.sh
```

This builds the bridge, stages it into the Tauri bundle, and produces an AppImage at:

```
src-tauri/target/release/bundle/appimage/lsfg-vfi_<version>_amd64.AppImage
```

The AppImage bundles the bridge and opens as a normal desktop window: no browser or server at runtime. The GUI auto-detects the DLL, ffmpeg, and ffprobe; pick a video, an output folder, and hit Generate.

For development you can also run the local web GUI:

```bash
bun src/server.ts    # http://127.0.0.1:31340
```

## Performance example

Measured on an **Intel Core i5-8265U / UHD 620** (integrated GPU), 10-second 24 fps clip, **2× multiplier**, flow 0.5, performance mode ON, FP16 OFF, piped pipeline with VA-API encode:

| Source resolution | Bridge generation | Total wall time |
|---|---|---|
| 480p (854×480) | 2.5 s (96 fps) | **2.5 s** |
| 720p (1280×720) | 4.5 s (53 fps) | **4.6 s** |
| 1080p (1920×1080) | 9.7 s (25 fps) | **9.8 s** |

**Long clip (stress test):** a 10-minute 480p 25 fps clip at 2× completed in **2.6 minutes** — 15,040 input frames → 30,080 output frames at a sustained **~95 fps**, with duration preserved and no truncation. Performance scales linearly; there is no slowdown or memory growth over long runs.

With **Auto** mode (default), a 1080p source is generated at 720p and upscaled back — roughly 4.6 s total instead of 9.8 s, at some softness cost. On this GPU the UHD 620 runs frame generation well above real-time for 24 fps sources at every resolution tested.

Your numbers will vary with CPU, RAM pressure, and what else is running — close browsers/Steam before long jobs.

## Benchmark mode

The desktop app's **Find best settings** button (Advanced settings) runs a 3-second sample through the real decode → bridge → encode pipeline across 20 configurations — interpolation resolution × flow scale, plus low-power encode on the four fastest — then applies the winner to the GUI.

| Goal | Quality floor |
|---|---|
| Speed | any resolution or flow |
| Balanced (default) | at least 540p, flow ≥ 0.50 |
| Quality | full resolution, flow ≥ 0.75 |

On the UHD 620, Balanced typically picks 540p / flow 0.50 (~99 fps), Speed picks 480p / flow 0.25 (~113 fps), and Quality picks full-res / flow 0.75 (~33 fps). A full sweep takes about 30–60 seconds. The button is desktop-only; it is disabled in the dev web server.

## Upscaling and output

**Interpolate frames (lsfg)** is on by default. Turn it off to do **upscale-only**: decoded frames go straight to the encoder with no bridge and no DLL required, at the source frame rate.

**Upscale output** is off by default. When on, choose a target of **720p, 1080p, 1440p or 4K (2160p)**. Generation still happens at the interpolation resolution; the encoder then scales straight to the target — upscaling is the second stage, after frame generation, with no double scale.

**GPU upscale (VA-API)** is off by default. When on (and GPU encode is enabled), scaling uses `scale_vaapi` on the iGPU instead of FFmpeg's CPU Lanczos. On the UHD 620, 480p → 1080p scaling was ~19% faster on GPU; at 4K, GPU was 1.05 s vs 1.73 s CPU on a 3-second clip. The 4K VA-API *encode* dominates either way.

**Output filename** is prefilled as `<video>_lsfg.mp4`. Edit it to rename the output, or enter a full path to override the output folder.

**Live preview (CPU)** shows a downscaled stream beside the log while a job runs, with a selectable 5–30 fps rate. Above 15 fps the GUI warns that generation may slow.

## Settings

- **Multiplier**: 2×–8× generated frames per source frame
- **Interpolation resolution**: Full, 720p, or 480p. Lower resolutions are much faster (lsfg generates ~95 fps at 720p vs ~48 at 1080p) and the output is upscaled back to the source resolution — softer, but a good speed/quality trade
- **Shared memory (experimental)**: frames pass through `/dev/shm` instead of pipes. It makes the bridge stage faster but runs decode → bridge → encode sequentially, so total wall-clock time is usually **worse** than the default piped concurrent pipeline. Off by default; only enable if you have a specific reason. Automatically falls back if tmpfs allocation fails
- **Flow scale**: 0.25–1.0 (0.5 is a good default)
- **Performance mode**: ON: on Intel iGPUs it is the difference between ~4 fps and ~100 fps
- **FP16**: OFF: crashes on Intel UHD 620
- The GUI previews the exact output fps from the probed source before you start

## CLI usage

```bash
ffmpeg -i input.mp4 -f rawvideo -pix_fmt rgba - \
| ./build/bridge --dll /path/to/lsfg-vk.dll --width 1920 --height 1080 \
    --flow 0.5 --multiplier 2 --performance --no-fp16 \
| ffmpeg -init_hw_device vaapi=va:/dev/dri/renderD128 -filter_hw_device va \
    -f rawvideo -pix_fmt rgba -s 1920x1080 -r 48 -i - \
    -vf format=nv12,hwupload -c:v h264_vaapi -qp 20 output.mp4
```

## Contributing

Bug reports, feature requests and pull requests are welcome at <https://github.com/TheOwn68/lsfg-vfi/issues>.

- **Issues** — search existing issues first, then include your distro, GPU, Vulkan and VA-API versions, the exact settings or command used, and the full log. Reproducible reports get fixed fastest.
- **Pull requests** — fork the repo, build with `bun install` and `make LSFG_SRC=/path/to/lsfg-vk/src`, and describe what you changed and measured. Speed claims should include wall-clock time, source resolution, multiplier and hardware.
- **Keep lsfg-vk out** — never commit its DLL, source tree, or a compiled bridge. Users supply their own.
- **Releases** — credit reporters in the release notes when their issue drove a fix.


## License

lsfg-vfi is licensed under **GPL-3.0-or-later** (see `LICENSE`). Versions up to 1.2.0 were MIT; this relicensing applies to new versions only.

The lsfg-vk DLL itself is **CC-BY-NC-ND-4.0**: non-commercial, no derivatives.

**LSFG-VK is not included.** Users must independently obtain and provide their own compatible LSFG-VK DLL. LSFG-VFI does not distribute LSFG-VK or claim ownership of it. This tool contains none of its DLL, libraries, or source; users supply their own at build/run time. Third-party Vulkan headers are MIT/Apache-2.0 (see `THIRD_PARTY.md`).
