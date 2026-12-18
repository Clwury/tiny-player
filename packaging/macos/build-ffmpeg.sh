#!/usr/bin/env bash
# Native macOS SDK, also used by CI. Do not pick up optional Homebrew codecs.
set -euo pipefail
cd "$(dirname "$0")/../.."
[[ $(uname -s) == Darwin ]] || { echo "Requires a macOS host." >&2; exit 1; }
export MACOSX_DEPLOYMENT_TARGET=13.0
version=9.1
digest=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
archive="$PWD/target/ffmpeg-$version.tar.xz"
prefix="$PWD/target/macos-ffmpeg"
mkdir -p target
if [[ ! -f "$archive" ]]; then
    curl --fail --location --retry 3 --proto '=https' --proto-redir '=https' \
        --output "$archive.part" "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz"
    mv "$archive.part" "$archive"
fi
printf '%s  %s\n' "$digest" "$archive" | shasum -a 256 -c -
key="$(shasum -a 256 "$0" | cut -d' ' -f1)-$(uname -m)"
if [[ -f "$prefix/.built" && $(cat "$prefix/.built") == "$key" && -f "$prefix/lib/libavcodec.dylib" ]]; then
    exit 0
fi
src=$(mktemp -d "$PWD/target/ffmpeg-build.XXXXXXXX")
trap 'rm -rf "$src"' EXIT
tar -xf "$archive" -C "$src" --strip-components=1
cd "$src"
unset CPATH LIBRARY_PATH PKG_CONFIG_PATH FFMPEG_DIR
./configure --prefix="$prefix" --enable-shared --disable-static \
    --disable-autodetect --disable-doc --disable-debug --disable-programs \
    --disable-avdevice --disable-encoders --disable-muxers --disable-vulkan \
    --enable-videotoolbox --enable-audiotoolbox --enable-securetransport \
    --enable-pthreads --enable-zlib --enable-bzlib \
    --extra-ldflags=-Wl,-headerpad_max_install_names
for option in H264_VIDEOTOOLBOX_HWACCEL HEVC_VIDEOTOOLBOX_HWACCEL HTTPS_PROTOCOL ATEMPO_FILTER; do
    grep -q "^#define CONFIG_${option} 1$" config_components.h
done
make -j "${BUILD_JOBS:-4}"
make install
mkdir -p "$prefix/licenses"
cp COPYING* LICENSE.md "$prefix/licenses/"
cp ffbuild/config.mak "$prefix/"
printf '%s  ffmpeg-%s.tar.xz\n' "$digest" "$version" > "$prefix/source.sha256"
printf '%s\n' "$key" > "$prefix/.built"
