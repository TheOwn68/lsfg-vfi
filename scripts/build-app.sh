#!/usr/bin/env bash
# Build the native desktop app (bridge + Tauri bundle).
set -euo pipefail
cd "$(dirname "$0")/.."

BUN="${BUN:-$HOME/.bun/bin/bun}"

echo "==> Building bridge"
make

echo "==> Staging bridge for Tauri"
mkdir -p src-tauri/binaries
cp build/bridge src-tauri/binaries/bridge

echo "==> Syncing UI into dist"
mkdir -p dist
cp src/index.html dist/index.html

echo "==> Building Tauri app"
./node_modules/.bin/tauri build

echo "==> Done"
find src-tauri/target/release/bundle -maxdepth 3 -type f | sort
