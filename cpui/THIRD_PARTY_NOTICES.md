# Third-party notices — CPUI builds (Linux / Windows)

## lsfg-vfi

GNU General Public License v3.0 (see the repository `LICENSE`).

## CPUI

The GUI framework (`cpui` 0.3.x and its crates) is Apache-2.0,
copyright DEEIX AI and contributors, https://github.com/DEEIX-AI/cpui.

## lsfg-vk Linux pipeline (bridge dependency)

The Linux bridge is built against lsfg-vk pipeline/helper sources,
CC-BY-NC-ND-4.0, https://git.lsfg-vk.dev/lsfg-vk. The bridge is built
locally by the user's build script (not redistributed here); the source
is cloned from upstream at build time.

## lsfg-vk Windows fork (Windows bridge dependency)

The Windows `bridge.exe` is derived from the GPL-3.0 lsfg-vk Windows fork
(`lsfg-vk-common` / `lsfg-vk-backend`, SPDX GPL-3.0-or-later). The Windows
zip includes the GPL license and a `SOURCE/` folder with the bridge source
and the fork backend sources used to build it.

## Lossless.dll / lsfg-vk.dll

Proprietary. Never bundled. Users supply their own copy from Lossless
Scaling at runtime.

## FFmpeg / FFprobe

External runtime dependency, not bundled (LGPL/GPL depending on the build
you install).

## Vulkan headers, loader, MoltenVK

Build- or system-level dependencies of the user's platform
(Apache-2.0-style licenses); not bundled in these builds.
