# lsfg-vfi for Windows (beta)

1. Unzip the package anywhere and keep all files together.
2. Install `ffmpeg.exe` and `ffprobe.exe` and add them to your PATH.
3. Make sure WebView2 runtime is installed (it ships with Windows 11).
4. Run `lsfg-vfi.exe`.
5. In Advanced settings, point **lsfg-vk.dll** at your own `Lossless.dll` from Lossless Scaling.

The Windows bridge is built from the GPL-3.0 lsfg-vk Windows fork and reads shaders from `Lossless.dll`. `lsfg-vk.dll` is not used on Windows.

See `README.md` for usage and `LICENSE` for the project license. Source for the GPL bridge is in `SOURCE/`.
