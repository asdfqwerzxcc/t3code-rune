#!/usr/bin/env bash
# Package the native desktop app, HelmR host and T3-RPC shim. No Node server is built or staged.
set -euo pipefail
cd "$(dirname "$0")/.."
export OUT="$PWD/out" VERSION=${VERSION:-0.1.0}

uname_s=$(uname -s)
uname_m=$(uname -m)
case "${TARGET_PLATFORM:-$uname_s}" in
  win32|windows|MINGW*|MSYS*|CYGWIN*) platform=windows ;;
  darwin|Darwin|macos) platform=macos ;;
  linux|Linux) platform=linux ;;
  *) echo "unknown platform: ${TARGET_PLATFORM:-$uname_s}" >&2; exit 1 ;;
esac
case "${TARGET_ARCH:-$uname_m}" in
  x86_64|amd64|x64) export ARCH=x64 ;;
  aarch64|arm64) export ARCH=arm64 ;;
  *) echo "unknown architecture: ${TARGET_ARCH:-$uname_m}" >&2; exit 1 ;;
esac

cd apps/desktop-rune
if [[ $platform == windows ]]; then
  case "${uname_s:-}" in
    MINGW*|MSYS*|CYGWIN*) bin=target/release ;;
    *) [[ $ARCH == x64 ]] || { echo "only x64 Windows cross packages are supported" >&2; exit 1; }
       bin=target/x86_64-pc-windows-msvc/release ;;
  esac
  export BINARY="$PWD/$bin/t3code.exe"
  export HOST="$PWD/$bin/helmr-host.exe"
  export SHIM="$PWD/$bin/helmr-t3shim.exe"
else
  export BINARY="$PWD/target/release/t3code"
  export HOST="$PWD/target/release/helmr-host"
  export SHIM="$PWD/target/release/helmr-t3shim"
fi
bash "packaging/$platform/build.sh"
