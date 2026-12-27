#!/usr/bin/env bash
# Provision ALSA headers for a rootless container build of `cpal`.
#
# Why: `owb-audio` links cpal, which needs alsa-sys -> pkg-config `alsa`. Images
# that ship only the runtime library (libasound2) cannot build it. This script
# unpacks the Debian dev package into a user-writable prefix and writes a
# pkg-config file pointing at it.
#
# Usage:  scripts/alsa-dev.sh [version]      (default 1.2.14-1+deb13u1)
# Then:   export PKG_CONFIG_PATH="${XDG_CACHE_HOME:-$HOME/.cache}/owb/alsa-dev/pc"
# (or install the real package: `sudo apt-get install libasound2-dev pkg-config`)
set -euo pipefail

VERSION="${1:-1.2.14-1+deb13u1}"
PREFIX="${ALSA_DEV_PREFIX:-${XDG_CACHE_HOME:-$HOME/.cache}/owb/alsa-dev}"
DEB="libasound2-dev_${VERSION}_amd64.deb"
URL="http://deb.debian.org/debian/pool/main/a/alsa-lib/${DEB}"

if [ -f "$PREFIX/usr/include/alsa/asoundlib.h" ]; then
  echo "alsa headers already present in $PREFIX"
else
  tmp="$(mktemp -d)"
  echo "downloading $URL"
  curl -sSL -o "$tmp/$DEB" "$URL"
  mkdir -p "$PREFIX"
  dpkg-deb -x "$tmp/$DEB" "$PREFIX"
  rm -rf "$tmp"
fi

mkdir -p "$PREFIX/pc" "$PREFIX/lib"
# The dev package's `libasound.so` is a relative symlink to `libasound.so.2.0.0`,
# which only the runtime package installs. Point it at the system runtime library
# so `-lasound` resolves at link time.
RUNTIME_LIB="$(ldconfig -p | awk '/libasound\.so\.2 .*x86-64/ {print $NF; exit}')"
RUNTIME_LIB="${RUNTIME_LIB:-/usr/lib/x86_64-linux-gnu/libasound.so.2.0.0}"
ln -sf "$RUNTIME_LIB" "$PREFIX/lib/libasound.so"

cat > "$PREFIX/pc/alsa.pc" <<PC
prefix=$PREFIX/usr
exec_prefix=\${prefix}
libdir=$PREFIX/lib
includedir=\${prefix}/include

Name: alsa
Description: Advanced Linux Sound Architecture (local dev prefix)
Version: ${VERSION%%-*}
Requires:
Libs: -L\${libdir} -lasound
Libs.private: -lm -ldl -lpthread -lrt
Cflags: -I\${includedir}
PC

echo "pkg-config file: $PREFIX/pc/alsa.pc"
PKG_CONFIG_PATH="$PREFIX/pc" pkg-config --modversion alsa
echo "export PKG_CONFIG_PATH=\"$PREFIX/pc\""
