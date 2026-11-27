# lsfg-vfi

Fast video frame interpolation using your own lsfg-vk engine. Decode video → generate frames with lsfg → encode with VA-API. No neural network, no minutes-long waits for short clips.

A thin bridge plus a clean desktop GUI. The GUI and orchestration are TypeScript (Bun); a small C++ bridge talks to lsfg-vk's pipeline API — the only part that must be C++, since that API has no C ABI.

**Nothing from lsfg-vk is bundled.** You supply:

- your `lsfg-vk.dll` (from your own copy of Lossless Scaling)
- your lsfg-vk source tree (build-time only)
- FFmpeg with VA-API support

## Requirements

- FFmpeg + ffprobe with `h264_vaapi`
- Vulkan + Vulkan-Hpp (headers vendored, patched for header version >= 350)
- G++ with C++20 + LTO
- Bun and Node package manager for the Tauri CLI
- Rust toolchain (for the native app)
- lsfg-vk source tree and `lsfg-vk.dll`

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

The AppImage bundles the bridge and opens as a normal desktop window — no browser or server at runtime. The GUI auto-detects the DLL, ffmpeg, and ffprobe; pick a video, an output folder, and hit Generate.

For development you can also run the local web GUI:

```bash
bun src/server.ts    # http://127.0.0.1:31340
```

## Settings

- **Multiplier**: 2×–8× generated frames per source frame
- **Flow scale**: 0.25–1.0 (0.5 is a good default)
- **Performance mode**: ON — on Intel iGPUs it is the difference between ~4 fps and ~100 fps
- **FP16**: OFF — crashes on Intel UHD 620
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

## License

Your code here is MIT. lsfg-vk itself is **CC-BY-NC-ND-4.0** — non-commercial, no derivatives. This tool contains none of its DLL, libraries, or source; users supply their own at build/run time. Third-party Vulkan headers are MIT/Apache-2.0 (see `THIRD_PARTY.md`).
