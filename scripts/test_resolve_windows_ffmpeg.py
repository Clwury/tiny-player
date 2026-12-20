import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import resolve_windows_ffmpeg as resolver


class LatestFfmpegTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.downloads = self.root / "latest"
        self.downloads.mkdir()
        self.output = self.root / "sdk/native-lock.json"
        self.recipe_commit = "a" * 40
        self.tag = "n9.1"
        self.filename = "ffmpeg-n9.1-latest-win64-lgpl-shared-9.1.zip"

    def archive(self, directories=None, version="n9.1-10-g123abcd-20261207"):
        if directories is None:
            directories = (self.filename.removesuffix(".zip"),)
        archive = self.downloads / self.filename
        with zipfile.ZipFile(archive, "w") as output:
            for directory in directories:
                output.writestr(f"{directory}/include/libavutil/ffversion.h", f'#define FFMPEG_VERSION "{version}"\n')
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.downloads / "checksums.sha256").write_text(f"{digest}  {archive.name}\n")
        return archive, digest

    def test_latest_sdk_preserves_other_pins_and_records_actual_sources(self):
        archive, digest = self.archive()
        original_path = resolver.ROOT / "packaging/windows/native-lock.json"
        original_bytes = original_path.read_bytes()
        original = json.loads(original_bytes)
        self.assertEqual(resolver.resolve(self.downloads, self.output, self.recipe_commit, self.tag), digest)
        resolved = json.loads(self.output.read_text())
        self.assertEqual(resolved["ffmpeg"]["version"], "n9.1-10-g123abcd-20261207")
        self.assertEqual(resolved["ffmpeg"]["source_url"], "https://github.com/FFmpeg/FFmpeg/tree/123abcd")
        self.assertTrue(resolved["ffmpeg"]["build_source"].endswith(self.recipe_commit))
        for key in ("tools", "packages", "target", "python", "installer"):
            self.assertEqual(resolved[key], original[key])
        self.assertEqual(original_path.read_bytes(), original_bytes)
        self.assertEqual((self.output.parent / "downloads" / archive.name).read_bytes(), archive.read_bytes())

    def test_checksum_mismatch_rejects_download_before_creating_lock(self):
        archive, _ = self.archive()
        archive.write_bytes(archive.read_bytes() + b"changed")
        with self.assertRaisesRegex(ValueError, "SHA256 verification"):
            resolver.resolve(self.downloads, self.output, self.recipe_commit, self.tag)
        self.assertFalse(self.output.exists())

    def test_missing_or_duplicate_checksum_is_rejected(self):
        self.archive()
        checksums = self.downloads / "checksums.sha256"
        valid = checksums.read_text()
        for contents in ("", valid * 2):
            with self.subTest(contents=contents):
                checksums.write_text(contents)
                with self.assertRaisesRegex(ValueError, "exactly one"):
                    resolver.resolve(self.downloads, self.output, self.recipe_commit, self.tag)

    def test_incompatible_or_ambiguous_archive_is_rejected(self):
        for directories in (("ffmpeg-n8.1-100-g123abcd-win64-lgpl-shared-8.1",), ("first", "second")):
            with self.subTest(directories=directories):
                self.archive(directories)
                with self.assertRaises(ValueError):
                    resolver.resolve(self.downloads, self.output, self.recipe_commit, self.tag)
                self.assertFalse(self.output.exists())

    def test_invalid_build_recipe_commit_is_rejected(self):
        self.archive()
        with self.assertRaisesRegex(ValueError, "full Git commit"):
            resolver.resolve(self.downloads, self.output, "latest", self.tag)

    def test_version_header_must_match_the_selected_branch(self):
        for version in ("n9.0.3-100-g123abcd", "n9.10-10-g123abcd", "n9.1-dev-100-g123abcd"):
            with self.subTest(version=version):
                self.archive(version=version)
                with self.assertRaisesRegex(ValueError, r"versioned FFmpeg 9\.1"):
                    resolver.resolve(self.downloads, self.output, self.recipe_commit, self.tag)
                self.assertFalse(self.output.exists())

    def test_download_uses_the_maintenance_branch_of_a_patch_release(self):
        _, digest = self.archive(version="n9.1.2-4-g123abcd")
        github_output = self.root / "github-output"
        script = resolver.ROOT / "scripts/resolve_windows_ffmpeg.py"

        def download(arguments, *, check):
            self.assertTrue(check)
            self.assertEqual(arguments[:-1], [
                "gh", "release", "download", "latest", "--repo", resolver.REPOSITORY,
                "--pattern", self.filename, "--pattern", "checksums.sha256", "--dir",
            ])
            for file in self.downloads.iterdir():
                shutil.copy2(file, Path(arguments[-1]) / file.name)

        with (
            patch.object(sys, "argv", [str(script), "--tag", "n9.1.2", "--output", str(self.output)]),
            patch.dict(os.environ, GITHUB_OUTPUT=str(github_output)),
            patch("subprocess.run", side_effect=download),
            patch("subprocess.check_output", return_value=self.recipe_commit + "\n"),
        ):
            runpy.run_path(str(script), run_name="__main__")

        self.assertEqual(github_output.read_text(), f"sha256={digest}\n")
        resolved = json.loads(self.output.read_text())
        self.assertEqual(resolved["ffmpeg"]["version"], "n9.1.2-4-g123abcd")

    def test_rejects_development_and_other_major_tags(self):
        for tag in ("n9.2-dev", "n9.1.3-rc1", "n8.1.4", "n10.0"):
            with self.subTest(tag=tag):
                with self.assertRaisesRegex(ValueError, "stable FFmpeg n9"):
                    resolver.release_asset(tag)


if __name__ == "__main__":
    unittest.main()
