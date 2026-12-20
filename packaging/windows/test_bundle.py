import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import bundle
import prepare
from smoke_test import compare_with_zip


class WindowsBundleTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory())) / "测试 player"
        cache = root / "target"
        cache.mkdir(parents=True)
        (root / "Cargo.toml").write_text('[package]\nversion = "1.2.3-rc.4"\n')
        self.dist = root / "dist"
        self.name = "tiny-player-1.2.3-rc.4-windows-x86_64"
        self.archive = self.dist / f"{self.name}.zip"
        self.setup = self.dist / f"{self.name}-setup.exe"
        self.enterContext(patch.object(bundle, "ROOT", root))
        self.enterContext(patch.object(bundle, "CACHE", cache))
        self.enterContext(patch.object(prepare, "CACHE", cache))
        self.enterContext(patch.object(bundle, "load_tools"))
        self.enterContext(patch.object(bundle, "collect_payload", self.collect_payload))

    @staticmethod
    def collect_payload(stage, lock, version):
        (stage / "share").mkdir(parents=True)
        (stage / "share/资源.txt").write_bytes(b"asset")
        (stage / "tiny-player.exe").write_bytes(b"executable")
        (stage / "manifest.json").write_text(json.dumps({"version": version}))

    def test_portable_only_needs_no_installer_downloads(self):
        with patch.object(bundle, "download") as download:
            bundle.build_bundle(offline=True)
            download.assert_not_called()
        self.assertFalse(self.setup.exists())
        with zipfile.ZipFile(self.archive) as archive:
            self.assertEqual(archive.read(f"{self.name}/share/资源.txt"), b"asset")
        installed = self.dist / self.name
        compare_with_zip(self.archive, installed)
        (installed / "share/资源.txt").write_bytes(b"changed")
        with self.assertRaisesRegex(RuntimeError, "differs from ZIP"):
            compare_with_zip(self.archive, installed)

    def test_installer_uses_audited_files_and_preserves_prerelease_version(self):
        def compile_setup(command, *, check):
            self.assertTrue(check)
            if command[0].name == "ISCC.exe":
                work = command[0].parent.parent
                self.assertIn(f"/DPayloadDir={work / 'payload'}", command)
                self.assertIn("/DAppVersion=1.2.3-rc.4", command)
                self.assertIn("/DNumericVersion=1.2.3.0", command)
                self.assertIn(f"/F{self.setup.stem}", command)
                (work / self.setup.name).write_bytes(b"installer")

        with (
            patch.object(bundle, "download", return_value=Path("tool")),
            patch.object(subprocess, "run", side_effect=compile_setup),
        ):
            bundle.build_bundle(installer=True)
        for artifact in (self.archive, self.setup):
            checksum = self.dist / f"{artifact.name}.sha256"
            self.assertEqual(checksum.read_bytes(), f"{prepare.sha256(artifact)}  {artifact.name}\n".encode())

    def test_failed_installer_keeps_previous_release_intact(self):
        self.dist.mkdir()
        previous = self.dist / self.name
        previous.mkdir()
        (previous / "old.txt").write_bytes(b"previous")
        self.archive.write_bytes(b"old ZIP")
        self.setup.write_bytes(b"old setup")
        with self.assertRaisesRegex(RuntimeError, "cached dependency"):
            bundle.build_bundle(installer=True, offline=True)
        with (
            patch.object(bundle, "download", return_value=Path("tool")),
            patch.object(subprocess, "run"),
            self.assertRaisesRegex(RuntimeError, "did not produce"),
        ):
            bundle.build_bundle(installer=True)
        self.assertEqual((previous / "old.txt").read_bytes(), b"previous")
        self.assertEqual(self.archive.read_bytes(), b"old ZIP")
        self.assertEqual(self.setup.read_bytes(), b"old setup")

    def test_locked_installer_rolls_back_zip_and_its_checksum(self):
        self.dist.mkdir()
        work = self.dist.parent / "target"
        files = [work / name for name in (self.archive.name, self.archive.name + ".sha256", self.setup.name)]
        for path in files:
            path.write_bytes(b"new")
            (self.dist / path.name).write_bytes(b"old")
        stage = work / "payload"
        stage.mkdir()
        rename = Path.rename

        def locked_setup(path, target):
            if path == self.setup:
                raise PermissionError("installer is in use")
            return rename(path, target)

        with patch.object(Path, "rename", locked_setup), self.assertRaises(PermissionError):
            bundle.publish_bundle(stage, self.dist / self.name, files)
        self.assertEqual({p.name: p.read_bytes() for p in self.dist.iterdir()},
                         {p.name: b"old" for p in files})
        self.assertTrue(stage.is_dir())
