#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} == --help ]]; then
    cat <<'EOF'
Usage: scripts/package-linux.sh [--skip-image-build]
Build x86_64 Linux tar.gz and AppImage packages with a glibc 2.39 baseline using Docker.
Outputs: dist/*.tar.gz, dist/*.AppImage, dist/*.AppImage.zsync, their tar/AppImage *.sha256,
         and dist/*.manifest.json
Environment: CONTAINER_ENGINE (docker), BUILD_JOBS (4),
             TINY_LINUX_IMAGE (tiny-player-builder:glibc2.39),
             TINY_APPIMAGE_REPOSITORY (GitHub owner/repository; defaults to Cargo.toml)
--skip-image-build uses an already built image (for CI's cached Buildx build).
Building the image requires Git to resolve the latest stable FFmpeg n9 release.
EOF
    exit 0
fi
skip_image_build=0
if [[ $# == 1 && $1 == --skip-image-build ]]; then
    skip_image_build=1
elif [[ $# != 0 ]]; then
    echo 'Unexpected arguments; use --help.' >&2
    exit 2
fi
[[ $(uname -m) == x86_64 ]] || { echo 'Build on an x86_64 Linux host.' >&2; exit 1; }
repo_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
engine=${CONTAINER_ENGINE:-docker}
builder_image=${TINY_LINUX_IMAGE:-tiny-player-builder:glibc2.39}
build_jobs=${BUILD_JOBS:-4}
[[ $build_jobs =~ ^[1-9][0-9]*$ ]] || { echo 'BUILD_JOBS must be positive.' >&2; exit 2; }
command -v "$engine" >/dev/null
mkdir -p "$repo_dir/dist" "$repo_dir/target/linux-x86_64-glibc2.39"
if [[ $skip_image_build == 0 ]]; then
    ffmpeg_release=$(bash "$repo_dir/scripts/resolve-ffmpeg-release.sh")
    read -r ffmpeg_tag ffmpeg_commit <<< "$ffmpeg_release"
    printf 'FFmpeg release %s (%s)\n' "$ffmpeg_tag" "$ffmpeg_commit"
    "$engine" build --platform linux/amd64 --tag "$builder_image" \
        --build-arg "FFMPEG_REF=$ffmpeg_commit" "$repo_dir/packaging/linux"
fi
"$engine" run --rm --interactive --platform linux/amd64 --user "$(id -u):$(id -g)" \
    --workdir /build \
    --mount "type=bind,src=$repo_dir,dst=/src,readonly" \
    --mount "type=bind,src=$repo_dir/target/linux-x86_64-glibc2.39,dst=/build" \
    --mount "type=bind,src=$repo_dir/dist,dst=/out" \
    --env "CARGO_BUILD_JOBS=$build_jobs" \
    --env TINY_APPIMAGE_REPOSITORY \
    "$builder_image" bash -s <<'BUILD'
set -euo pipefail
[[ $(uname -m) == x86_64 && $(getconf GNU_LIBC_VERSION) == 'glibc 2.39' ]]
# Cargo discovers configuration from its working directory, independently of
# --manifest-path. Keep the checkout's machine-local .cargo config out of builds.
python3 -B /src/packaging/linux/appimage.py --verify-tools /opt/appimage
unset TINY_ASSET_DIR RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C target-cpu=x86-64'
cargo build --manifest-path /src/Cargo.toml --locked --release --target x86_64-unknown-linux-gnu
python3 /src/packaging/linux/bundle.py \
    --binary "$CARGO_TARGET_DIR/x86_64-unknown-linux-gnu/release/tiny-player" \
    --output /out
BUILD
