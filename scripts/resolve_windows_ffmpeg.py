"""Use BtbN's LGPL shared SDK from the selected FFmpeg release branch."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
REPOSITORY = "FFmpeg-Builds/FFmpeg-Builds"


def release_asset(tag):
    match = re.fullmatch(r"n(9\.[0-9]+)(?:\.[0-9]+)?", tag)
    if not match:
        raise ValueError("Expected a stable FFmpeg n9 release tag")
    branch = match[1]
    return branch, f"ffmpeg-n{branch}-latest-win64-lgpl-shared-{branch}.zip"


def resolve(downloads, output, build_commit, tag):
    branch, filename = release_asset(tag)
    if not re.fullmatch(r"[0-9a-f]{40}", build_commit):
        raise ValueError("Expected the FFmpeg-Builds recipe's full Git commit")
    archive = downloads / filename
    checksums = (downloads / "checksums.sha256").read_text(encoding="utf-8")
    expected = []
    for line in checksums.splitlines():
        fields = line.split()
        if len(fields) == 2 and fields[1].lstrip("*") == filename:
            expected.append(fields[0])
    if len(expected) != 1 or not re.fullmatch(r"[0-9a-f]{64}", expected[0]):
        raise ValueError("Latest FFmpeg archive must have exactly one valid SHA256 entry")
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if digest != expected[0]:
        raise ValueError("Latest FFmpeg archive failed SHA256 verification")
    with zipfile.ZipFile(archive) as source:
        root = archive.stem
        if {name.split("/", 1)[0] for name in source.namelist()} != {root}:
            raise ValueError(f"Expected a single FFmpeg {branch} x64 LGPL shared SDK directory")
        try:
            header = source.read(f"{root}/include/libavutil/ffversion.h").decode("utf-8")
        except KeyError as error:
            raise ValueError("Expected the SDK's generated FFmpeg version header") from error
    # The floating archive directory contains 'latest'; ffversion.h records the
    # actual upstream version, Git commit and BtbN build date.
    version_pattern = (
        rf'^#define\s+FFMPEG_VERSION\s+"(n{re.escape(branch)}'
        r'(?:\.[0-9]+)?-[0-9]+-g([0-9a-f]+)(?:-[0-9]{8})?)"\s*$'
    )
    match = re.search(version_pattern, header, re.MULTILINE)
    if not match:
        raise ValueError(f"Expected a versioned FFmpeg {branch} x64 LGPL shared SDK")
    lock = json.loads((ROOT / "packaging/windows/native-lock.json").read_text(encoding="utf-8"))
    lock["ffmpeg"] = dict(
        name="ffmpeg", version=match[1], filename=filename,
        url=f"https://github.com/{REPOSITORY}/releases/download/latest/{filename}",
        sha256=digest,
        build_source=f"https://github.com/{REPOSITORY}/tree/{build_commit}",
        source_url=f"https://github.com/FFmpeg/FFmpeg/tree/{match[2]}",
    )
    # prepare.py reuses this already verified download; no second floating-URL fetch.
    cached = output.parent / "downloads" / filename
    cached.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(archive, cached)
    output.write_text(json.dumps(lock, indent=2) + "\n", encoding="utf-8")
    return digest


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True, help="Selected upstream FFmpeg stable release tag")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    _, filename = release_asset(args.tag)
    with tempfile.TemporaryDirectory(prefix="tiny-player-ffmpeg-") as directory:
        subprocess.run([
            "gh", "release", "download", "latest", "--repo", REPOSITORY,
            "--pattern", filename, "--pattern", "checksums.sha256", "--dir", directory,
        ], check=True)
        build_commit = subprocess.check_output([
            "gh", "api", f"repos/{REPOSITORY}/commits/latest", "--jq", ".sha",
        ], text=True).strip()
        digest = resolve(Path(directory), args.output, build_commit, args.tag)
    if "GITHUB_OUTPUT" in os.environ:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
            output.write(f"sha256={digest}\n")
    print(f"Latest FFmpeg verified; build-local native lock: {args.output}")
