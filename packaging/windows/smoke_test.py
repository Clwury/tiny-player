"""Exercise both Windows release formats on a clean Windows CI runner."""

import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import zipfile

from prepare import ROOT, sha256


def run_setup(executable, *options):
    subprocess.run([
        executable, "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-", *options,
    ], check=True, timeout=180)


def installed_version():
    import winreg

    key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\dev.tiny-player.TinyPlayer_is1"
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, key) as registration:
            return winreg.QueryValueEx(registration, "DisplayVersion")[0]
    except FileNotFoundError:
        return None


def compare_with_zip(archive, installed):
    with zipfile.ZipFile(archive) as package:
        package.getinfo(f"{archive.stem}/tiny-player.exe")
        package.getinfo(f"{archive.stem}/manifest.json")
        for member in package.infolist():
            relative = Path(member.filename).relative_to(archive.stem)
            with package.open(member) as source:
                expected = hashlib.file_digest(source, "sha256").hexdigest()
            if sha256(installed / relative) != expected:
                raise RuntimeError(f"Installed file differs from ZIP: {relative}")


def main():
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    name = f"tiny-player-{version}-windows-x86_64"
    archive = ROOT / "dist" / f"{name}.zip"
    setup = ROOT / "dist" / f"{name}-setup.exe"
    for artifact in (archive, setup):
        checksum = artifact.parent / f"{artifact.name}.sha256"
        if checksum.read_text(encoding="ascii") != f"{sha256(artifact)}  {artifact.name}\n":
            raise RuntimeError(f"Invalid checksum for {artifact.name}")

    desktop = Path(os.environ["USERPROFILE"]) / "Desktop/Tiny Player.lnk"
    menu = Path(os.environ["APPDATA"]) / "Microsoft/Windows/Start Menu/Programs/Tiny Player.lnk"
    if installed_version() is not None or menu.exists() or desktop.exists():
        raise RuntimeError("Smoke test requires a clean account without Tiny Player installed")

    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as work:
        installed = Path(work) / "Tiny Player 安装测试"
        uninstaller = installed / "uninstall/unins000.exe"
        try:
            run_setup(setup, "/LANG=zhCN", f"/DIR={installed}")
            if not menu.is_file() or desktop.exists() or not uninstaller.is_file():
                raise RuntimeError("Unexpected shortcuts or missing uninstaller")
            if installed_version() != version:
                raise RuntimeError("Incorrect version registered in Windows")
            compare_with_zip(archive, installed)

            # Reuse the previous directory and replace an existing, modified file.
            (installed / "README.txt").write_bytes(b"repair this file")
            run_setup(setup, "/LANG=en", "/TASKS=desktopicon")
            if not desktop.is_file():
                raise RuntimeError("Missing optional desktop shortcut")
            compare_with_zip(archive, installed)
        finally:
            if uninstaller.is_file():
                run_setup(uninstaller)
        leftovers = (installed / "tiny-player.exe", menu, desktop)
        if installed_version() is not None or any(path.exists() for path in leftovers):
            raise RuntimeError("Uninstall left the registration, executable or shortcuts behind")


if __name__ == "__main__":
    main()
