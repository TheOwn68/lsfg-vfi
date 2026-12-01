# Windows port — work in progress (local branch, nothing pushed)

## Current Windows bridge

`windows/build-bridge.sh` builds `windows/bridge.exe` against the **lsfg-vk
Windows fork** backend (GPL-3.0-or-later). `windows/bridge-win.cpp` uses the
fork's Vulkan helpers and Win32 handle exchange on a single device, avoiding
the broken cross-device upstream path. It needs **Lossless.dll**, not
lsfg-vk.dll, and Windows DLL detection prefers Lossless.dll.

Do not publish the fork-derived binary or patched fork sources — GPL applies.

## What works locally

- `bridge/bridge.cpp` is Win32-guarded: pipe I/O uses the CRT descriptors, shared-memory paths report "not supported on Windows", and Linux-only pipe resizing is excluded.
- `cargo check --target x86_64-pc-windows-gnu` passes. The only blocker was `libc::statfs`, now `#[cfg(unix)]` with a Windows stub.
- DLL detection checks the usual Windows Steam folders (`C:\Program Files (x86)\Steam\...\Lossless Scaling`) for `lsfg-vk.dll` and `Lossless.dll`.
- `./windows/build-bridge.sh` cross-compiles **bridge.exe** with MinGW-w64 and official Vulkan headers. The link succeeds without `libvulkan` because Vulkan-Hpp resolves entry points at runtime.

## Win32 handle patch (2026-12-01)

A Windows smoke test reported `vk::PhysicalDevice::createDeviceUnique: -7
(VK_ERROR_EXTENSION_NOT_PRESENT)`. The bridge and helper were requesting the
Linux `*_fd` extensions. They now switch to `VK_KHR_external_memory_win32` /
`VK_KHR_external_semaphore_win32`, with `ShareHandle = HANDLE` on Windows,
win32 image-memory import, and win32 semaphore export/import. The cross-build
needs `-DVK_USE_PLATFORM_WIN32_KHR`.

Copy-patched files and a fresh `bridge.exe` are in `windows/dist/` for local
testing. **Do not publish that folder** — it contains third-party lsfg-vk
source.

## Verified on Windows 11 (UHD 620, Vulkan 1.3.215)

`windows/dist/bridge.exe` was tested over SSH on a Windows 11 laptop with
`lsfg-vk.dll` copied from Linux. Fixes required:

1. Win32 external-memory/semaphore extensions in **both** the bridge and
   `lsfg-vk-pipeline/src/lsfgvk.cpp` (the pipeline created its own device).
2. Vulkan 1.3 has no `hostImageCopy`; added a staging-buffer transfer fallback.
3. Windows stdin/stdout default to text mode — set `_O_BINARY`, otherwise
   byte `0x1A` in raw frames is treated as EOF and zero frames are read.

Result: 1 s / 24 input frames at 852×480 → 48 output frames in ~0.49 s,
`smoke.mp4` verified as 852×480 / 48 frames. This is roughly the same speed as
the Linux bridge on the same clip.

`Lossless.dll` also works now: its shader resources use IDs +254 from the v2
DLL, with a base of 49 (+23 perf, +49 fp32). The v2 patch that creates
`generate0/1/2` doesn't apply to its bytecode, so those variants fall back to
the unpatched generate shader. Some performance variants are missing and fall
back to the quality shader.

Performance note: the Vulkan 1.3 staging-buffer fallback costs ~27 ms/frame on
readback, and software x264 `fast` encoded only ~20 fps. Windows now uses
`-preset ultrafast` (measured 1.62 s vs 11.9 s for 240 frames).

## What is NOT done

The GUI is not a Windows app yet: no Tauri NSIS/MSI bundle, Windows installer,
or DLL auto-detection in the shipped binary path. The smoke test drives the
bridge directly with a cmd batch file. The [Windows fork](https://github.com/56TR/lsfg-vk-windows)
remains the reference for win32 handle usage.

`Lossless.dll` is the v1 engine; the current bridge calls the lsfg-vk v2 pipeline API and cannot use it directly. The Windows fork reads `Lossless.dll`'s shader resources at runtime, which is the route to pursue.

## Still to do

1. Adapt the bridge to the Windows fork backend API (or port the fork's win32 patches onto upstream while keeping the v2 API).
2. Replace VA-API encode with the existing software `libx264` fallback; optionally add QSV/NVENC later.
3. Add a Tauri Windows bundle target (NSIS/MSI) and a Windows installer.
4. Test on a Windows 11 machine with a Vulkan 1.3+ driver, then compare speed against the Linux baseline.

Nothing here is published — this branch is local only.
