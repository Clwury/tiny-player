#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -s) == Darwin ]] || { echo "Requires a macOS host." >&2; exit 1; }
bash packaging/macos/build-ffmpeg.sh
source packaging/macos/env.sh
cargo build --release --locked --bin tiny-player
python3 -B packaging/macos/bundle.py "$CARGO_TARGET_DIR/release/tiny-player"
