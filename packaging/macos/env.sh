# Source from the repository root after building the pinned SDK.
export MACOSX_DEPLOYMENT_TARGET=13.0
export FFMPEG_DIR="$PWD/target/macos-ffmpeg"
export PKG_CONFIG_PATH="$FFMPEG_DIR/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="$PKG_CONFIG_PATH"
export CARGO_TARGET_DIR="$PWD/target/macos-cargo"
unset TINY_ASSET_DIR
