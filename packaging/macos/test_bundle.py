import os
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
from unittest.mock import call, patch

import bundle


class BundleTests(unittest.TestCase):
    def test_bundle_versions_and_minimum_system(self):
        info = bundle.bundle_plist("1.4.2-rc.7", "125")
        self.assertEqual(plistlib.loads(plistlib.dumps(info)), info)
        self.assertEqual(info["CFBundleShortVersionString"], "1.4.2")
        self.assertEqual(info["TinyPlayerVersion"], "1.4.2-rc.7")
        self.assertEqual(info["client-name"], "Tiny Player")
        self.assertEqual(info["CFBundleVersion"], "125")
        self.assertEqual(info["LSMinimumSystemVersion"], "13.0")
        for version, build in [("0.1", "1"), ("1.2.3", "0"), ("1.2.3", "1/2")]:
            with self.assertRaises(ValueError):
                bundle.bundle_plist(version, build)

    def test_dylib_has_only_one_approved_location(self):
        name = "libavcodec.63.dylib"
        self.assertEqual(bundle.bundled_path(name, False), "@loader_path/" + name)
        self.assertEqual(bundle.bundled_path(name, True), "@executable_path/../Frameworks/" + name)
        for invalid in ["../" + name, "libavcodec.dylib", "libvulkan.1.dylib", name + ".bak"]:
            with self.assertRaises(ValueError):
                bundle.bundled_path(invalid, False)
        self.assertTrue(bundle.system("/usr/lib/libobjc.A.dylib"))
        self.assertTrue(bundle.system("/System/Library/Frameworks/Metal.framework/Metal"))
        for path in ["/usr/local/lib/x", "/usr/lib/../local/x", "@rpath/a", "/opt/homebrew/x"]:
            self.assertFalse(bundle.system(path))

    def test_otool_skips_library_identity_and_preserves_spaces(self):
        lines = """a.dylib:
        /path to/a.dylib (compatibility version 1.0.0, current version 1.0.0)
        /path to/b.dylib (compatibility version 1.0.0, current version 1.0.0)"""
        with patch.object(bundle, "output", return_value=lines):
            self.assertEqual(bundle.dependencies(Path("a.dylib")), ["/path to/b.dylib"])
            self.assertEqual(len(bundle.dependencies(Path("tiny-player"))), 2)

    def test_relocation_rejects_ambient_or_escaping_native_libraries(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            (root / "lib").mkdir()
            sibling = root / "libavcodec.63.dylib"
            sibling.touch()
            link = root / "lib" / sibling.name
            link.symlink_to(sibling)
            for dep in [str(link), "/opt/homebrew/lib/" + sibling.name, "@rpath/" + sibling.name]:
                with patch.object(bundle, "SDK", root), patch.object(bundle, "dependencies", return_value=[dep]):
                    with self.assertRaises(ValueError):
                        bundle.relocate(root / "main", root, True)

    def test_rejected_notarization_cannot_be_stapled(self):
        for target in (Path("test.app"), Path("test.dmg")):
            with self.subTest(target=target), patch.object(bundle, "archive"), patch.object(bundle, "run") as run:
                with patch.object(bundle, "output", return_value='{"status":"Invalid"}'):
                    with self.assertRaises(RuntimeError):
                        bundle.notarize(target, Path("."), "test")
                run.assert_not_called()

    def test_dmg_has_its_own_signature_and_notarization_ticket(self):
        image = Path("Tiny Player.dmg")
        with (
            patch.dict(os.environ, TINY_MACOS_KEYCHAIN="release.keychain-db"),
            patch.object(bundle, "run") as run,
            patch.object(bundle, "output", return_value='{"status":"Accepted"}') as output,
        ):
            bundle.sign(image, "Developer ID Application")
            bundle.notarize(image, Path("."), "profile")
        run.assert_has_calls([
            call("codesign", "--force", "--sign", "Developer ID Application", "--timestamp",
                 "--keychain", "release.keychain-db", "--identifier", f"{bundle.BUNDLE_ID}.dmg", image),
            call("xcrun", "stapler", "staple", image),
            call("xcrun", "stapler", "validate", image),
            call("spctl", "--assess", "--type", "open", "--context", "context:primary-signature",
                 "--verbose=2", image),
        ])
        output.assert_called_once_with(
            "xcrun", "notarytool", "submit", image, "--keychain-profile", "profile",
            "--keychain", "release.keychain-db", "--wait", "--output-format", "json",
        )

    def test_dmg_rejects_bad_shortcut_or_app_and_always_detaches(self):
        with tempfile.TemporaryDirectory() as work, patch.object(bundle, "run") as run:
            temp = Path(work)
            mount = temp / "Mounted DMG"
            mount.mkdir()
            shortcut = mount / "Applications"
            shortcut.symlink_to("/tmp")
            with self.assertRaisesRegex(ValueError, "Applications"):
                bundle.verify_dmg(temp / "test.dmg", "arm64", temp)
            run.assert_called_with("hdiutil", "detach", "-quiet", mount)

            run.reset_mock()
            shortcut.unlink()
            shortcut.symlink_to("/Applications")
            (mount / "Tiny Player.app").symlink_to(temp)
            with self.assertRaisesRegex(ValueError, "Tiny Player.app"):
                bundle.verify_dmg(temp / "test.dmg", "arm64", temp)
            run.assert_called_with("hdiutil", "detach", "-quiet", mount)

    def test_dmg_install_is_checked_after_ejecting_the_volume(self):
        with tempfile.TemporaryDirectory() as work, patch.object(bundle, "run") as run:
            temp = Path(work)
            mount = temp / "Mounted DMG"
            app = mount / "Tiny Player.app"
            app.mkdir(parents=True)
            (mount / "Applications").symlink_to("/Applications")
            installed = temp / "Test Applications" / app.name
            with patch.object(bundle, "smoke_test") as smoke:
                run.attach_mock(smoke, "check_install")
                bundle.verify_dmg(temp / "test.dmg", "arm64", temp)
            run.assert_has_calls([
                call("ditto", app, installed),
                call("hdiutil", "detach", "-quiet", mount),
                call.check_install(installed, "arm64", temp),
            ])

    def test_signing_is_opt_in_and_partial_credentials_fail(self):
        script = Path(__file__).with_name("sign-ci.sh")
        for extra, expected in [({}, 0), ({"MACOS_SIGN_IDENTITY": "incomplete"}, 1)]:
            process = subprocess.run(
                ["bash", script], env={"PATH": os.defpath, **extra}, capture_output=True, text=True,
            )
            self.assertEqual(process.returncode, expected, process.stderr)
            self.assertIn("ad-hoc" if expected == 0 else "Incomplete", process.stdout + process.stderr)


if __name__ == "__main__":
    unittest.main()
