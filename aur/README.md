# Publishing to the AUR

The `PKGBUILD` and `.SRCINFO` here are ready to publish. Two things to do first:

## 1. Get an AUR account and maintainer identity

1. Register at https://aur.archlinux.org/account/register
2. Log in, then add your SSH public key at https://aur.archlinux.org/account/ (under "SSH Public Keys")
3. Your maintainer string is `YourUsername <you@example.com>` — the email doesn't have to be public, but use one you control.

Then edit `PKGBUILD` line 1:

```bash
# Maintainer: YourUsername <you@example.com>
```

Regenerate `.SRCINFO` after editing:

```bash
makepkg --printsrcinfo > .SRCINFO
```

## 2. Test the build (recommended)

```bash
makepkg -si
```

This fetches the source tarball, clones lsfg-vk from upstream, builds the bridge + Tauri binary, and installs it. Users still supply their own `lsfg-vk.dll` at runtime.

## 3. Publish

```bash
git clone ssh://aur@aur.archlinux.org/lsfg-vfi.git
cp PKGBUILD .SRCINFO /path/to/cloned/lsfg-vfi/
cd /path/to/cloned/lsfg-vfi
git add PKGBUILD .SRCINFO
git commit -m "Initial release"
git push
```

Then users can install with:

```bash
yay -S lsfg-vfi
```
