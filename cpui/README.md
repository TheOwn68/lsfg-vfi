# lsfg-vfi (CPUI build)

Native Rust GUI for lsfg-vfi, built on [CPUI](https://github.com/DEEIX-AI/cpui)
(Apache-2.0): CPU-rendered, immediate mode, no WebView.

## Platforms

| Platform | Status |
| --- | --- |
| Linux x86_64 | Tested (Intel UHD 620, VA-API) |
| Windows x86_64 | Tested (Windows 10, software x264) |
| macOS | Not released for this build |

## Requirements

- FFmpeg + FFprobe on `PATH`
- A Vulkan-capable GPU and driver
- Your own `lsfg-vk.dll` (Linux) or `Lossless.dll` (Windows) from
  Lossless Scaling. The DLL is never bundled.

## Models

The Model selector offers LSFG **3.1** (default) and **4.0**.

- 3.1 supports performance mode.
- 4.0 has no performance mode and is disabled on Windows until the
  Windows backend gains the LSFG 4 pipeline.
- 4.0 requires lsfg-vk 2.1.0+ and LSFG 4 shaders in the DLL. Building the
  Linux bridge against 2.1.0 needs Clang with a large constexpr budget:

```bash
make -C .. LSFG_SRC=/path/to/lsfg-vk-2.1.0 \
  CXX=clang++ CXXFLAGS="-std=c++20 -O2 -fconstexpr-steps=200000000"
```

## Build

```bash
cargo build --release
cargo build --release --target x86_64-pc-windows-gnu   # Windows (MinGW)
```

## Package

Linux AppImage:

```bash
./scripts/install-cpui.sh --build
```

Windows: bundle `lsfg-vfi-cpui.exe` with `bridge.exe`; the optional
elevated installer source lives in `windows/` (`install.exe` embeds
`install.ps1`, which installs FFmpeg if missing and needs no WebView2).

## License

GPL-3.0 for lsfg-vfi; CPUI is Apache-2.0. See the repository `LICENSE`
and the release notices.
