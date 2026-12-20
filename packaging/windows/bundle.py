"""Build the Windows x64 ZIP and installer from the same audited application."""

import argparse
from contextlib import ExitStack
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import zipfile

from prepare import CACHE, LOCK_PATH, ROOT, download, load_tools, sha256

# Only OS components may be left out. Do not treat an arbitrary DLL found on
# this build machine as a Windows component (e.g. vcruntime or codec SDK DLLs).
SYSTEM_DLLS = set("""
advapi32.dll avrt.dll bcrypt.dll bcryptprimitives.dll cabinet.dll cfgmgr32.dll
combase.dll comctl32.dll comdlg32.dll crypt32.dll cryptbase.dll cryptnet.dll cryptsp.dll
d2d1.dll d3d11.dll d3d12.dll d3dcompiler_47.dll dcomp.dll dbghelp.dll dnsapi.dll
dwmapi.dll dwrite.dll dxgi.dll dxva2.dll gdi32.dll hid.dll icuuc.dll imm32.dll iphlpapi.dll
kernel32.dll kernelbase.dll mf.dll mfplat.dll mfreadwrite.dll mfuuid.dll
mmdevapi.dll mpr.dll msacm32.dll msimg32.dll msvcrt.dll ncrypt.dll netapi32.dll normaliz.dll
ntdll.dll ole32.dll oleacc.dll oleaut32.dll opengl32.dll powrprof.dll propsys.dll
psapi.dll rpcrt4.dll secur32.dll setupapi.dll shcore.dll shell32.dll shlwapi.dll
ucrtbase.dll uiautomationcore.dll user32.dll userenv.dll usp10.dll uxtheme.dll version.dll
windowscodecs.dll winhttp.dll wininet.dll winmm.dll winspool.drv wintrust.dll
wldap32.dll ws2_32.dll wtsapi32.dll
""".split())


def is_system(name):
    return name in SYSTEM_DLLS or name.startswith(("api-ms-win-", "ext-ms-win-"))


def inspect(path):
    import pefile

    with pefile.PE(str(path)) as pe:
        if pe.FILE_HEADER.Machine != 0x8664:
            raise RuntimeError(f"Not an x64 binary: {path}")
        dependencies = set()
        for directory in ("DIRECTORY_ENTRY_IMPORT", "DIRECTORY_ENTRY_DELAY_IMPORT"):
            dependencies.update(entry.dll.decode("ascii").lower()
                                for entry in getattr(pe, directory, []))
        for symbol in getattr(getattr(pe, "DIRECTORY_ENTRY_EXPORT", None), "symbols", []):
            if symbol.forwarder:
                name = symbol.forwarder.decode("ascii").split(".")[0].lower()
                dependencies.add(name + ".dll")
        return dict(machine="x86_64", subsystem=pe.OPTIONAL_HEADER.Subsystem,
                    imports=sorted(dependencies))


def verify(directory):
    binaries = {p.name.lower(): p for p in directory.iterdir()
                if p.suffix.lower() in (".dll", ".exe")}
    if "tiny-player.exe" not in binaries:
        raise RuntimeError("Missing tiny-player.exe")
    if "vulkan-1.dll" not in binaries:
        raise RuntimeError("Missing dynamically loaded Vulkan loader")
    inspected = {}
    for name, path in sorted(binaries.items()):
        metadata = inspect(path)
        for dependency in metadata["imports"]:
            if not is_system(dependency) and dependency not in binaries:
                raise RuntimeError(f"Missing {dependency}, required by {name}")
        inspected[name] = metadata
    if inspected["tiny-player.exe"]["subsystem"] != 2:
        raise RuntimeError("Expected a Windows GUI executable (no console window).")
    if not (directory / "share/tiny-player/assets/icons/play.svg").is_file():
        raise RuntimeError("Missing application assets")
    manifest_path = directory / "manifest.json"
    if manifest_path.is_file():
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        for name, expected in manifest["files"].items():
            path = directory / name
            if not path.is_file() or path.stat().st_size != expected["size"] or sha256(path) != expected["sha256"]:
                raise RuntimeError(f"Payload checksum mismatch: {name}")
    return inspected


def collect_rust_licenses(destination):
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--locked", "--offline", "--format-version", "1",
        "--filter-platform", "x86_64-pc-windows-msvc",
    ], cwd=ROOT, text=True, encoding="utf-8"))
    resolved = {node["id"] for node in metadata["resolve"]["nodes"]}
    index = []
    for package in metadata["packages"]:
        if package["id"] not in resolved:
            continue
        source = Path(package["manifest_path"]).parent
        files = set()
        if package.get("license_file"):
            files.add(source / package["license_file"])
        # Workspace crates may inherit their license file from the repo root.
        for parent in [source, *list(source.parents)[:3]]:
            for pattern in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*"):
                files.update(path for path in parent.glob(pattern) if path.is_file())
            if files:
                break
        folder = destination / f"{package['name']}-{package['version']}"
        folder.mkdir(parents=True, exist_ok=True)
        for path in files:
            shutil.copy2(path, folder / path.name)
        index.append({key: package.get(key) for key in
                      ("name", "version", "license", "repository", "source")})
    (destination / "index.json").write_text(json.dumps(index, indent=2) + "\n")


def collect_payload(stage, lock, version):
    paths = json.loads((CACHE / "paths.json").read_text())
    stage.mkdir()
    executable = ROOT / "target/x86_64-pc-windows-msvc/release/tiny-player.exe"
    shutil.copy2(executable, stage / "tiny-player.exe")
    sources = {}
    for directory in (Path(paths["ffmpeg"]) / "bin", Path(paths["msys"]) / "bin"):
        for dll in directory.glob("*.dll"):
            key = dll.name.lower()
            if key in sources and sha256(sources[key]) != sha256(dll):
                raise RuntimeError(f"Conflicting DLL: {key}")
            sources[key] = dll
    pending = ["tiny-player.exe"]
    copied = set()
    # Vulkan can also be loaded dynamically. Ship the pinned Khronos loader,
    # while the GPU's actual Vulkan driver remains supplied by the system.
    pending.append("vulkan-1.dll")
    while pending:
        dependency = pending.pop()
        if dependency in copied or is_system(dependency):
            continue
        target = stage / dependency
        if not target.exists():
            source = sources.get(dependency)
            if source is None:
                raise RuntimeError(f"No pinned provider for {dependency}")
            shutil.copy2(source, target)
        copied.add(dependency)
        pending.extend(inspect(target)["imports"])
    shutil.copytree(ROOT / "assets", stage / "share/tiny-player/assets")
    shutil.copy2(Path(__file__).with_name("README.txt"), stage / "README.txt")
    shutil.copy2(ROOT / "LICENSE", stage / "LICENSE")
    licenses = stage / "licenses"
    shutil.copytree(Path(paths["msys"]) / "share/licenses", licenses / "native")
    collect_rust_licenses(licenses / "rust")
    (licenses / "ffmpeg").mkdir(parents=True)
    shutil.copy2(Path(paths["ffmpeg"]) / "LICENSE.txt", licenses / "ffmpeg/LICENSE.txt")
    # Preserve the distributor's detailed notices/build information as supplied.
    if (Path(paths["ffmpeg"]) / "doc").is_dir():
        shutil.copytree(Path(paths["ffmpeg"]) / "doc", licenses / "ffmpeg/doc")
    build_info = stage / "build-info"
    build_info.mkdir()
    shutil.copy2(LOCK_PATH, build_info / LOCK_PATH.name)
    shutil.copy2(ROOT / "Cargo.lock", build_info / "Cargo.lock")
    shutil.copytree(CACHE / "native/package-info", build_info / "native-packages")
    ffmpeg_commit = re.search(r"-g([0-9a-f]+)", lock["ffmpeg"]["version"])
    ffmpeg_source = lock["ffmpeg"].get("source_url") or (
        "https://github.com/FFmpeg/FFmpeg/tree/" + ffmpeg_commit[1]
        if ffmpeg_commit else "https://github.com/FFmpeg/FFmpeg/tree/release/9.0"
    )
    (licenses / "SOURCES.txt").write_text(
        "Native library source and build recipes:\n"
        + lock["ffmpeg"]["build_source"] + "\n"
        + ffmpeg_source + "\n"
        + "https://github.com/msys2/MINGW-packages\n"
        + "MSYS2 package build metadata and recipe SHA256: ../build-info/native-packages/*/BUILDINFO\n"
        + "Exact binary versions, URLs and hashes: ../build-info/native-lock.json\n"
        + "FFmpeg and libplacebo are dynamically linked and can be replaced with ABI-compatible DLLs.\n",
        encoding="utf-8")
    binaries = verify(stage)
    manifest = dict(
        name="Tiny Player", version=version, target=lock["target"],
        built_at=datetime.now(timezone.utc).isoformat(),
        rustc=subprocess.check_output(["rustc", "-V"], text=True).strip(),
        commit=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        source_modified=bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT)),
        native_lock_sha256=sha256(LOCK_PATH), binaries=binaries,
        files={str(p.relative_to(stage)).replace("\\", "/"): dict(size=p.stat().st_size, sha256=sha256(p))
               for p in sorted(stage.rglob("*")) if p.is_file()},
    )
    (stage / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"Verified {len(binaries)} x64 binaries.")


def build_installer(stage, setup, version, tools, offline):
    bootstrap = download(tools["compiler"], offline)
    messages = download(tools["chinese"], offline)
    compiler = setup.parent / "inno"
    # Extract the pinned compiler in portable mode, scoped to this build.
    subprocess.run([
        bootstrap, "/PORTABLE=1", "/CURRENTUSER", "/NOICONS", "/SP-",
        "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", f"/DIR={compiler}",
    ], check=True)
    # Match build.rs: the PE resource is numeric, the display version is SemVer.
    numeric_version = re.split(r"[-+]", version, maxsplit=1)[0] + ".0"
    subprocess.run([
        compiler / "ISCC.exe", "/Q", f"/O{setup.parent}", f"/F{setup.stem}",
        f"/DAppVersion={version}", f"/DNumericVersion={numeric_version}",
        f"/DPayloadDir={stage}", f"/DChineseMessages={messages}",
        Path(__file__).with_name("tiny-player.iss"),
    ], check=True)
    if not setup.is_file() or not setup.stat().st_size:
        raise RuntimeError(f"Inno Setup did not produce {setup.name}")


def build_zip(stage, archive, name):
    # Cargo's unpacked license files can carry Unix epoch timestamps.
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED,
                         compresslevel=6, strict_timestamps=False) as output:
        for path in sorted(stage.rglob("*")):
            if path.is_file():
                output.write(path, Path(name) / path.relative_to(stage))


def publish_bundle(stage, destination, files):
    """Restore the previous set if Windows locks a file during publication."""
    dist = destination.parent
    dist.mkdir(exist_ok=True)
    suffix = datetime.now().strftime(".previous-%Y%m%d-%H%M%S-%f")
    previous_files = []
    with ExitStack() as rollback:
        for source in files:
            target = dist / source.name
            if target.is_dir():
                raise IsADirectoryError(target)
            if target.exists():
                previous = target.rename(dist / (target.name + suffix))
                rollback.callback(previous.rename, target)
                previous_files.append(previous)
            source.rename(target)
            rollback.callback(target.rename, source)

        # Preserve the previous unpacked directory, including any user additions.
        if destination.exists():
            previous = destination.rename(dist / (destination.name + suffix))
            rollback.callback(previous.rename, destination)
        stage.rename(destination)
        rollback.pop_all()
    for previous in previous_files:
        previous.unlink()


def build_bundle(*, installer=False, offline=False):
    lock = json.loads(LOCK_PATH.read_text())
    load_tools(lock, offline=True)
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    name = f"tiny-player-{version}-windows-x86_64"
    dist = ROOT / "dist"
    destination = dist / name
    with tempfile.TemporaryDirectory(dir=CACHE) as temporary:
        work = Path(temporary)
        stage = work / "payload"
        collect_payload(stage, lock, version)
        archive = work / f"{name}.zip"
        build_zip(stage, archive, name)
        artifacts = [archive]
        if installer:
            setup = work / f"{name}-setup.exe"
            build_installer(stage, setup, version, lock["installer"], offline)
            artifacts.append(setup)
        files = []
        for artifact in artifacts:
            checksum = work / f"{artifact.name}.sha256"
            checksum.write_text(f"{sha256(artifact)}  {artifact.name}\n", encoding="ascii", newline="\n")
            files.extend([artifact, checksum])

        publish_bundle(stage, destination, files)
        print(f"Application directory: {destination}")
        for artifact in artifacts:
            output = dist / artifact.name
            print(f"{output} ({output.stat().st_size / 1024**2:.1f} MiB)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    operation = parser.add_mutually_exclusive_group()
    operation.add_argument("--verify", type=Path)
    operation.add_argument("--installer", action="store_true", help="Also generate the Inno Setup installer")
    parser.add_argument("--offline", action="store_true", help="Only use cached installer dependencies")
    args = parser.parse_args()
    if args.verify:
        load_tools(json.loads(LOCK_PATH.read_text()), offline=True)
        print(json.dumps(verify(args.verify), indent=2))
    else:
        build_bundle(installer=args.installer, offline=args.offline)
