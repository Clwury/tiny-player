"""Build and verify a macOS ZIP and drag-to-install DMG from one signed app."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[2]
NAME = "Tiny Player"
BUNDLE_ID = "dev.tiny-player.TinyPlayer"
EXECUTABLE = "tiny-player"
SDK = ROOT / "target/macos-ffmpeg"
LIBRARY = re.compile(r"lib(?:avcodec|avformat|avutil|avfilter|swscale|swresample)\.[0-9]+\.dylib")
DEPLOYMENT = "13.0"


def output(*args: object) -> str:
    return subprocess.check_output(args, text=True).strip()


def run(*args: object, **options: object) -> None:
    subprocess.run(args, check=True, **options)


def bundle_plist(version: str, build: str) -> dict:
    match = re.fullmatch(r"(\d+\.\d+\.\d+)(?:[-+][0-9A-Za-z.+-]+)?", version)
    if not match or not re.fullmatch(r"[1-9][0-9]*", build):
        raise ValueError("expected a semantic version and positive build number")
    return {
        "CFBundleDisplayName": NAME,
        "CFBundleName": NAME,
        "CFBundleExecutable": EXECUTABLE,
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundlePackageType": "APPL",
        "CFBundleIconFile": "TinyPlayer.icns",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleShortVersionString": match[1],
        "CFBundleVersion": build,
        "CFBundleDevelopmentRegion": "en",
        "CFBundleLocalizations": ["en", "zh-Hans", "zh-Hant"],
        "TinyPlayerVersion": version,
        "client-name": NAME,
        "LSMinimumSystemVersion": DEPLOYMENT,
        "LSApplicationCategoryType": "public.app-category.video",
        "NSHighResolutionCapable": True,
        "NSSupportsAutomaticGraphicsSwitching": True,
        "NSLocalNetworkUsageDescription": "Connect to your Emby server on the local network.",
    }


def dependencies(binary: Path) -> list[str]:
    lines = output("otool", "-L", binary).splitlines()[1:]
    if not lines:
        raise ValueError(f"missing Mach-O load commands in {binary.name}")
    # The first dylib line is its LC_ID_DYLIB, not a dependency.
    if binary.suffix == ".dylib":
        lines = lines[1:]
    return [s.strip().split(" (compatibility version", 1)[0] for s in lines]


def system(name: str) -> bool:
    return name.startswith(("/usr/lib/", "/System/Library/")) and ".." not in Path(name).parts


def bundled_path(name: str, main: bool) -> str:
    if not LIBRARY.fullmatch(name):
        raise ValueError(f"unexpected native library {name}")
    return ("@executable_path/../Frameworks/" if main else "@loader_path/") + name


def relocate(binary: Path, frameworks: Path, main: bool) -> None:
    args = [] if main else ["-id", bundled_path(binary.name, False)]
    for path in dependencies(binary):
        if system(path):
            continue
        source = Path(path)
        if source.parent != SDK / "lib" or source.resolve().parent != (SDK / "lib").resolve():
            raise ValueError(f"unapproved dependency in {binary.name}: {path}")
        args.extend(["-change", path, bundled_path(source.name, main)])
        target = frameworks / source.name
        if not target.exists():
            shutil.copyfile(source, target)
            target.chmod(0o755)
            relocate(target, frameworks, False)
    if args:
        run("install_name_tool", *args, binary)


def audit(app: Path, arch: str) -> None:
    contents = app / "Contents"
    frameworks = contents / "Frameworks"
    libs = list(frameworks.iterdir())
    if len(libs) != 6 or {lib.name.split(".")[0] for lib in libs} != {
        "libavformat", "libavcodec", "libavutil", "libavfilter", "libswscale", "libswresample"
    }:
        raise ValueError("incomplete FFmpeg framework set")
    for binary in [contents / "MacOS" / EXECUTABLE, *libs]:
        if binary.is_symlink() or output("lipo", "-archs", binary) != arch:
            raise ValueError(f"wrong architecture or symlink: {binary}")
        if binary.suffix == ".dylib":
            identifier = output("otool", "-D", binary).splitlines()[1:]
            if identifier != [bundled_path(binary.name, False)]:
                raise ValueError(f"unexpected install name in {binary}")
        cmd = output("otool", "-l", binary)
        if "cmd LC_RPATH" in cmd:
            raise ValueError(f"unexpected runtime search path in {binary}")
        minimum = re.search(r"\bminos (\d+)\.(\d+)", cmd)
        if minimum is None or tuple(map(int, minimum.groups())) > tuple(map(int, DEPLOYMENT.split("."))):
            raise ValueError(f"invalid minimum macOS version for {binary}")
        for dep in dependencies(binary):
            if system(dep):
                continue
            name = Path(dep).name
            if dep != bundled_path(name, binary.name == EXECUTABLE) or not (frameworks / name).is_file():
                raise ValueError(f"unresolved dependency: {dep}")
    run("plutil", "-lint", contents / "Info.plist")
    run("codesign", "--verify", "--strict", "--deep", "--verbose=2", app)


def make_icon(resources: Path, temp: Path) -> None:
    icons = temp / "TinyPlayer.iconset"
    icons.mkdir()
    source = resources / "assets/icons/tiny-player.png"
    for points in [16, 32, 128, 256, 512]:
        for factor, suffix in [(1, ""), (2, "@2x")]:
            pixels = str(points * factor)
            icon = icons / f"icon_{points}x{points}{suffix}.png"
            run("sips", "-z", pixels, pixels, source, "--out", icon, stdout=subprocess.DEVNULL)
    run("iconutil", "-c", "icns", icons, "-o", resources / "TinyPlayer.icns")


def rust_notices(target: Path, arch: str) -> None:
    """Include the target dependency list and deduplicate shared license texts."""
    triple = "aarch64-apple-darwin" if arch == "arm64" else "x86_64-apple-darwin"
    metadata = json.loads(output("cargo", "metadata", "--format-version", "1", "--locked",
                                 "--manifest-path", ROOT / "Cargo.toml", "--filter-platform", triple))
    licenses: dict[str, list[str]] = {}
    with target.open("w", encoding="utf-8") as notices:
        for package in metadata["packages"]:
            name = f"{package['name']} {package['version']}"
            print(name, package["license"] or "", package["repository"] or "", file=notices)
            source = Path(package["manifest_path"]).parent
            files = {source / package["license_file"]} if package["license_file"] else set()
            for pattern in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*"):
                files.update(path for path in source.glob(pattern) if path.is_file())
            for path in sorted(files):
                body = path.read_text(encoding="utf-8", errors="replace").strip()
                if body:
                    licenses.setdefault(body, []).append(f"{name} ({path.name})")
        for body, names in licenses.items():
            print("\n", *names, "", body, sep="\n", file=notices)


def sign(target: Path, identity: str) -> None:
    args = ["codesign", "--force", "--sign", identity]
    if identity != "-":
        args.append("--timestamp")
        if keychain := os.environ.get("TINY_MACOS_KEYCHAIN"):
            args.extend(["--keychain", keychain])
    if target.suffix == ".dmg":
        args.extend(["--identifier", f"{BUNDLE_ID}.dmg"])
    else:
        if identity != "-":
            args.extend(["--options", "runtime"])
        for binary in sorted((target / "Contents/Frameworks").iterdir()):
            run(*args, binary)
    run(*args, target)


def archive(app: Path, target: Path) -> None:
    run("ditto", "-c", "-k", "--keepParent", "--sequesterRsrc", app, target)


def notarize(target: Path, temp: Path, profile: str) -> None:
    if target.suffix == ".dmg":
        submitted = target
        assessment = ["--type", "open", "--context", "context:primary-signature"]
    else:
        submitted = temp / "submission.zip"
        archive(target, submitted)
        assessment = ["--type", "execute"]
    args = ["--keychain-profile", profile]
    if keychain := os.environ.get("TINY_MACOS_KEYCHAIN"):
        args.extend(["--keychain", keychain])
    response = json.loads(output("xcrun", "notarytool", "submit", submitted,
                                 *args, "--wait", "--output-format", "json"))
    if response.get("status") != "Accepted":
        raise RuntimeError(f"notarization was not accepted: {response}")
    run("xcrun", "stapler", "staple", target)
    run("xcrun", "stapler", "validate", target)
    run("spctl", "--assess", *assessment, "--verbose=2", target)


def smoke_test(app: Path, arch: str, home: Path) -> None:
    audit(app, arch)
    # No Homebrew, user settings or dyld overrides.
    run(app / "Contents/MacOS" / EXECUTABLE, "--check-bundle",
        cwd=app.parent, env={"HOME": str(home), "PATH": "/usr/bin:/bin"}, timeout=20)


def verify_dmg(image: Path, arch: str, temp: Path) -> None:
    run("codesign", "--verify", "--strict", "--verbose=2", image)
    run("hdiutil", "verify", "-quiet", image)
    mount = temp / "Mounted DMG"
    installed = temp / "Test Applications" / f"{NAME}.app"
    run("hdiutil", "attach", "-quiet", "-readonly", "-nobrowse", "-noautoopen",
        "-mountpoint", mount, image)
    try:
        link = mount / "Applications"
        if not link.is_symlink() or link.readlink() != Path("/Applications"):
            raise ValueError("DMG must link Applications to /Applications")
        app = mount / installed.name
        if app.is_symlink() or not app.is_dir():
            raise ValueError(f"DMG must contain {app.name}")
        run("ditto", app, installed)
    finally:
        run("hdiutil", "detach", "-quiet", mount)
    # The copied app must still work after the user ejects the image.
    smoke_test(installed, arch, temp)


def package(executable: Path) -> tuple[Path, Path]:
    arch = platform.machine()
    if sys.platform != "darwin" or arch not in ("arm64", "x86_64"):
        raise RuntimeError("a native macOS build is required")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    build = os.getenv("GITHUB_RUN_NUMBER", "1")
    identity = os.getenv("TINY_MACOS_SIGN_IDENTITY") or "-"
    profile = os.getenv("TINY_MACOS_NOTARY_PROFILE")
    if profile and identity == "-":
        raise ValueError("notarization requires a Developer ID Application identity")
    out = ROOT / "dist"
    out.mkdir(exist_ok=True)
    stem = f"tiny-player-{version}-macos-{arch}"
    with tempfile.TemporaryDirectory(dir=out) as work:
        temp = Path(work)
        # Only the app and the installation shortcut belong on the volume.
        volume = temp / "volume"
        app = volume / f"{NAME}.app"
        contents = app / "Contents"
        binary = contents / "MacOS" / EXECUTABLE
        resources = contents / "Resources"
        frameworks = contents / "Frameworks"
        for folder in (binary.parent, resources, frameworks):
            folder.mkdir(parents=True)
        shutil.copyfile(executable, binary)
        binary.chmod(0o755)
        relocate(binary, frameworks, True)
        (contents / "Info.plist").write_bytes(plistlib.dumps(bundle_plist(version, build)))
        shutil.copytree(ROOT / "assets", resources / "assets", ignore=shutil.ignore_patterns(".DS_Store"))
        make_icon(resources, temp)
        licenses = resources / "Licenses"
        shutil.copytree(SDK / "licenses", licenses / "FFmpeg")
        shutil.copyfile(ROOT / "LICENSE", licenses / "Tiny-Player.txt")
        shutil.copyfile(ROOT / "vendor/gpui_platform_apple/LICENSE-APACHE", licenses / "GPUI.txt")
        shutil.copyfile(ROOT / "vendor/LICENSE-Plays-MIT", licenses / "Plays.txt")
        rust_notices(licenses / "Rust.txt", arch)
        shutil.copyfile(ROOT / "packaging/macos/build-ffmpeg.sh", licenses / "FFmpeg/build-ffmpeg.sh")
        shutil.copyfile(SDK / "source.sha256", licenses / "FFmpeg/source.sha256")
        info = {
            "version": version, "build": build, "arch": arch, "minimum_system": DEPLOYMENT,
            "ffmpeg": (SDK / "source.sha256").read_text().strip(),
            "libraries": sorted(p.name for p in frameworks.iterdir()),
            "signature": "ad-hoc" if identity == "-" else "Developer ID",
            "notarization_requested": bool(profile),
        }
        (resources / "build.json").write_text(json.dumps(info, indent=2) + "\n")
        sign(app, identity)
        audit(app, arch)
        if profile:
            notarize(app, temp, profile)
        zip_path = temp / f"{stem}.zip"
        archive(app, zip_path)
        moved = temp / "Relocated 应用"
        run("ditto", "-x", "-k", zip_path, moved)
        smoke_test(moved / app.name, arch, temp)

        dmg_path = temp / f"{stem}.dmg"
        (volume / "Applications").symlink_to("/Applications", target_is_directory=True)
        run("hdiutil", "create", "-quiet", "-fs", "HFS+", "-format", "UDZO",
            "-volname", NAME, "-srcfolder", volume, dmg_path)
        sign(dmg_path, identity)
        if profile:
            notarize(dmg_path, temp, profile)
        verify_dmg(dmg_path, arch, temp)

        # Hash final, stapled bytes only after both installations passed.
        for artifact in (zip_path, dmg_path):
            with artifact.open("rb") as source:
                digest = hashlib.file_digest(source, "sha256").hexdigest()
            (temp / f"{artifact.name}.sha256").write_text(f"{digest}  {artifact.name}\n")
        for artifact in (zip_path, dmg_path):
            artifact.replace(out / artifact.name)
            checksum = temp / f"{artifact.name}.sha256"
            checksum.replace(out / checksum.name)
        print(info)
        return out / zip_path.name, out / dmg_path.name


if __name__ == "__main__":
    for path in package(Path(sys.argv[1]).resolve(strict=True)):
        print(path)
