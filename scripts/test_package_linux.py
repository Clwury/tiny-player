import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
NATIVE_PKG_CONFIG = "/opt/tiny-player/lib/pkgconfig:/opt/tiny-player/share/pkgconfig"


@unittest.skipUnless(
    sys.platform.startswith("linux") and platform.machine() == "x86_64",
    "requires Linux x86_64",
)
class LinuxPackageFFmpegTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="tiny-package-ffmpeg-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.checkout = self.root / "checkout with spaces"
        (self.checkout / "scripts").mkdir(parents=True)
        for name in ("package-linux.sh", "resolve-ffmpeg-release.sh"):
            shutil.copy2(ROOT / "scripts" / name, self.checkout / "scripts" / name)
        tools = self.root / "tools"
        tools.mkdir()
        git = tools / "git"
        git.write_text(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$FFMPEG_TEST_REFS\"\n"
        )
        git.chmod(0o755)
        engine = tools / "container-engine"
        engine.write_text(f"#!{sys.executable}\n" + '''
import os, sys
from pathlib import Path

if sys.argv[1] == "build":
    Path(os.environ["FFMPEG_TEST_BUILD"]).write_text("\\n".join(sys.argv[2:]))
elif sys.argv[1] != "run":
    raise SystemExit(f"Unexpected container command: {sys.argv[1]}")
''')
        engine.chmod(0o755)
        self.build = self.root / "build-arguments"
        self.environment = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"],
                                CONTAINER_ENGINE=str(engine), FFMPEG_TEST_BUILD=str(self.build))

    def package(self, refs):
        return subprocess.run(
            ["bash", str(self.checkout / "scripts/package-linux.sh")],
            cwd=self.root, env=dict(self.environment, FFMPEG_TEST_REFS=refs),
            capture_output=True, text=True, timeout=10,
        )

    def test_build_passes_the_latest_stable_tags_commit_to_docker(self):
        commit = "d" * 40
        result = self.package("\n".join([
            f"{'a' * 40}\trefs/tags/n9.9.12",
            f"{'b' * 40}\trefs/tags/n9.10",
            f"{'c' * 40}\trefs/tags/n9.10.2",
            f"{commit}\trefs/tags/n9.10.2^{{}}",
            f"{'e' * 40}\trefs/tags/n9.11-dev",
        ]))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"FFmpeg release n9.10.2 ({commit})", result.stdout)
        build_args = self.build.read_text().splitlines()
        self.assertEqual(build_args[build_args.index("--build-arg") + 1], f"FFMPEG_REF={commit}")

    def test_build_uses_the_commit_of_a_lightweight_tag(self):
        commit = "b" * 40
        result = self.package(f"{commit}\trefs/tags/n9.1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"FFMPEG_REF={commit}", self.build.read_text().splitlines())

    def test_build_stops_if_no_stable_tag_exists(self):
        result = self.package(f"{'a' * 40}\trefs/tags/n9.2-dev")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("No stable FFmpeg n9 release tag found", result.stderr)
        self.assertFalse(self.build.exists())


@unittest.skipUnless(
    sys.platform.startswith("linux") and platform.machine() == "x86_64" and shutil.which("cargo"),
    "requires Linux x86_64 and Cargo",
)
class LinuxPackageConfigTests(unittest.TestCase):
    def run_package_with_host_config(self, config_name):
        with tempfile.TemporaryDirectory(prefix="tiny-package-config-") as directory:
            root = Path(directory)
            checkout = root / "checkout with spaces"
            (checkout / "scripts").mkdir(parents=True)
            (checkout / ".cargo").mkdir()
            shutil.copy2(ROOT / "scripts/package-linux.sh", checkout / "scripts/package-linux.sh")
            config = checkout / ".cargo" / config_name
            original = (
                '[env]\n'
                'PKG_CONFIG_PATH = { value = "/host-only-sdk/pkgconfig", force = true }\n'
                'LD_LIBRARY_PATH = { value = "/host-only-sdk/lib", force = true }\n'
                'TINY_LIBPLACEBO_LIB_DIR = { value = "/host-only-sdk/lib", force = true }\n'
            )
            config.write_text(original)
            (checkout / "Cargo.toml").write_text(
                '[package]\nname = "package-config-probe"\nversion = "0.0.0"\nedition = "2024"\n',
            )
            (checkout / "Cargo.lock").write_text(
                'version = 4\n\n[[package]]\nname = "package-config-probe"\nversion = "0.0.0"\n',
            )
            (checkout / "src").mkdir()
            (checkout / "src/main.rs").write_text("fn main() {}\n")
            (checkout / "build.rs").write_text('''
fn main() {
    let observed = ["PKG_CONFIG_PATH", "TINY_LIBPLACEBO_LIB_DIR", "LD_LIBRARY_PATH"]
        .map(|name| std::env::var(name).unwrap_or_default()).join("\\n");
    std::fs::write(std::env::var("PROBE_CAPTURE").unwrap(), observed).unwrap();
}
''')
            tools = root / "tools"
            tools.mkdir()
            # Only the container boundary and artifact assembly are substituted.
            # The production shell script invokes real Cargo and rustc against
            # the probe crate, with the same mounts, cwd and SDK environment.
            engine = tools / "container-engine"
            engine.write_text(f"#!{sys.executable}\n" + '''
import os, shlex, subprocess, sys
arguments = sys.argv[1:]
assert arguments[0] == "run", arguments
mounts = {}
for index, argument in enumerate(arguments):
    if argument == "--mount":
        fields = dict(field.split("=", 1) for field in arguments[index + 1].split(",") if "=" in field)
        mounts[fields["dst"]] = fields["src"]
# In Docker /build is a sibling of /src, even though its backing directory
# lives under the host checkout. Keep those ancestors separate in this probe.
mounts["/build"] = os.environ["PROBE_BUILD"]
os.makedirs(mounts["/build"], exist_ok=True)
workdir = arguments[arguments.index("--workdir") + 1] if "--workdir" in arguments else "/src"
body = sys.stdin.read()
for destination, source in mounts.items():
    body = body.replace(destination, shlex.quote(source))
environment = os.environ.copy()
environment.update(
    CARGO_HOME=mounts["/build"] + "/cargo",
    CARGO_TARGET_DIR=mounts["/build"] + "/target",
    CARGO_NET_OFFLINE="true",
    PKG_CONFIG_PATH="/opt/tiny-player/lib/pkgconfig:/opt/tiny-player/share/pkgconfig",
    LD_LIBRARY_PATH="/opt/tiny-player/lib",
)
environment.pop("TINY_LIBPLACEBO_LIB_DIR", None)
result = subprocess.run(["bash", "-s"], input=body, text=True, cwd=mounts[workdir], env=environment)
sys.exit(result.returncode)
''')
            engine.chmod(0o755)
            getconf = tools / "getconf"
            getconf.write_text("#!/bin/sh\nprintf 'glibc 2.39\\n'\n")
            getconf.chmod(0o755)
            python = tools / "python3"
            python.write_text(f"#!{sys.executable}\n" + '''
import sys
assert any(argument.endswith(("/packaging/linux/appimage.py", "/packaging/linux/bundle.py"))
           for argument in sys.argv[1:]), sys.argv
''')
            python.chmod(0o755)
            environment = os.environ.copy()
            environment.update(
                PATH=str(tools) + os.pathsep + environment["PATH"],
                CONTAINER_ENGINE=str(engine),
                PROBE_CAPTURE=str(root / "observed"),
                PROBE_BUILD=str(root / "container-build"),
            )
            result = subprocess.run(
                ["bash", str(checkout / "scripts/package-linux.sh"), "--skip-image-build"],
                cwd=root, env=environment, capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            observed = (root / "observed").read_text().split("\n")
            self.assertEqual(observed[0], NATIVE_PKG_CONFIG)
            self.assertEqual(observed[1], "")
            self.assertNotIn("/host-only-sdk", observed[2])
            self.assertEqual(config.read_text(), original)

    def test_packaging_ignores_forced_host_sdk_config_toml(self):
        self.run_package_with_host_config("config.toml")

    def test_packaging_ignores_legacy_host_cargo_config(self):
        self.run_package_with_host_config("config")


if __name__ == "__main__":
    unittest.main()
