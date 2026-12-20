# Tiny Player

English | [简体中文](README.zh.md)

Tiny Player is a native Emby desktop client for Linux, Windows and macOS, built with Rust and GPUI. FFmpeg handles decoding. Linux and Windows use Vulkan and libplacebo for rendering. macOS displays SDR and HDR video through GPUI Metal.

## Features

- **Multiple servers**: Add, edit, and switch between Emby servers, with server icons and media counts.
- **Library browsing**: Browse movie and TV posters, search, manage favorites, continue watching, and select seasons and episodes.
- **Media details**: View title logos, overviews, ratings, runtime, release dates, resolution, and dynamic range information.
- **Playback and track selection**: Choose video versions, audio tracks, and subtitles, set language preferences, and sync playback progress.
- **Video processing** includes software decoding on all platforms, VideoToolbox and Metal EDR on macOS, VA-API on Linux, and Vulkan decoding and HDR tone mapping on Linux and Windows. Hardware decoding support depends on the GPU, driver, and video codec.
- **Playback controls**: Fullscreen, playback speed adjustment, subtitle size and position, a playback information overlay, and configurable memory and disk caches.
- **Subtitle appearance**: Text subtitle color, outline toggle and background presets, plus subtitle size and remembered vertical position. Bitmap subtitles keep their original styling and follow size, position and timing only.
- **Gamepad playback shortcuts**: Standard gamepad buttons control playback, seeking, volume, speed, subtitle size and position, and returning to media details.
- **Keep awake during video playback** requests that the system and display stay awake while playing. The request ends on pause, a buffering pause, playback completion or player closure.

## Screenshots

![Tiny Player media details and episode selection](docs/tiny-player-1.png)

![Tiny Player video playback and controls](docs/tiny-player-2.png)

## System Requirements

| Platform | Requirements |
| --- | --- |
| Linux prebuilt bundle | x86_64 GNU/Linux, glibc 2.39 or later, and a Wayland or X11 desktop session |
| Windows installer and portable ZIP | Windows 10 22H2 / Windows 11 x64, with a GPU and driver supporting Direct3D 11 |
| Linux and Windows video processing | A working Vulkan GPU driver, including when software decoding is used |
| macOS app | Apple Silicon running macOS 13 or later. Includes FFmpeg. No Vulkan or libplacebo required. |

The Linux prebuilt bundle includes FFmpeg, libplacebo, and selected dependencies. The system must also provide a Vulkan loader, ALSA and audio configuration, Fontconfig, FreeType, fonts, XKB keyboard data, system CA certificates, and GCC/C++ runtime libraries compatible with Ubuntu 24.04 (GCC 13) or later. The glibc 2.39 baseline applies to the prebuilt bundle; requirements for other builds depend on their build environment and dependencies.

Both Windows packages include multimedia dependencies and a Vulkan loader. The system must provide the GPU's Vulkan driver. Running Tiny Player requires no Rust, Python, Visual Studio, or separate FFmpeg installation.

The Linux bundle also requires host `libva.so.2`, `libva-drm.so.2`, and `libdrm.so.2` compatible with Ubuntu 24.04 or later. VA-API needs a compatible host driver and device access; optionally set `TINY_VAAPI_DEVICE=/dev/dri/renderD128`. User Auto tries Vulkan first on Linux NVIDIA GPUs and VA-API mapping first on other Linux GPUs, followed by the other GPU path and software decoding. Development settings retain **Force VA-API (copyback)** and include copyback before software in their Auto policy; `TINY_HWDEC=vaapi` and `auto-copy` select these development modes. Windows retains Vulkan followed by software. See [decoder settings](docs/settings.md) and [hardware verification](docs/playback-engine.md).
For the GPU performance path, select **Force VA-API (map to Vulkan)** or use `TINY_HWDEC=vaapi-vulkan`. This imports NV12/P010 through DMA-BUF without downloading the decoded YUV frame. It requires Vulkan external memory, DRM modifiers and synchronization support; forced-mode failures are reported, and copyback remains selectable in development settings.

On Linux, GPUI automatically tries to sample libplacebo’s BGRA8 output via DMA-BUF. The window and renderer must use the same GPU and Vulkan driver with compatible external memory and timeline semaphores. Check **Display → Video Path** in playback statistics. `DRM PRIME → DMA-BUF` and `Vulkan → DMA-BUF` avoid full-frame CPU transfers on the direct decode paths. Software decoding still uploads YUV. Incompatible devices use CPU BGRA. Set `TINY_PLAYER_DMABUF=0` before starting the app to force the original output path. See [Linux video output](docs/gpui-video-dmabuf.md).

On Windows, GPUI tries to sample a shared D3D11 texture written directly by libplacebo on Vulkan. Both devices must use the same adapter and support Win32 texture and fence sharing. **Display → Video Path** shows `Vulkan → D3D11` on the direct hardware path. `CPU YUV → D3D11` still uploads decoded pixels. Incompatible devices use CPU BGRA. Set `TINY_PLAYER_D3D11_SHARED=0` before launch to disable sharing. See [Windows video output](docs/gpui-video-win32.md).

On Linux, playback inhibits idle on Wayland windows whose compositor supports idle-inhibit, and independently requests session idle and sleep inhibition through `xdg-desktop-portal`. Failed session idle requests fall back to `org.freedesktop.ScreenSaver`; failed sleep requests fall back to logind. Sleep inhibition failures preserve successful idle inhibition. Session inhibition can remain effective across workspace switches; Wayland window inhibition alone depends on window visibility. If no mechanism is available, playback continues and the failure is logged. Manual locking and user-initiated sleep remain controlled by the system.

Playback file logging is off by default. Enable **General → Playback diagnostics → Playback debug log** in either settings dialog to record original playback messages, states, and error details at DEBUG level and above (DEBUG, INFO, WARN, ERROR) immediately. Each new playback overwrites the main log file; pausing, resuming, and seeking keep the current recording. The file location is shown beside the switch. Browsing and server API logs from other modules are excluded. See [logging settings](docs/settings.md#播放调试日志).

## Installation

### Arch Linux

Build and install using the repository's [PKGBUILD](PKGBUILD):

```sh
sudo pacman -S --needed base-devel git
git clone https://github.com/Clwury/tiny-player.git
cd tiny-player
makepkg -si
```

`makepkg` installs the declared build and runtime dependencies. Once installed, launch Tiny Player from your desktop application menu or run:

```sh
tiny-player
```

### Linux Prebuilt Bundle

For **x86_64 (64-bit Intel/AMD) GNU/Linux with glibc 2.39 or later**. Download `tiny-player-<version>-linux-x86_64.tar.gz` from [the latest GitHub release](https://github.com/Clwury/tiny-player/releases/latest).

Extract the complete archive and run the application. Replace `<version>` with the version of the downloaded bundle:

```sh
tar -xzf "tiny-player-<version>-linux-x86_64.tar.gz"
./tiny-player/bin/tiny-player
```

You can also install it for the current user without `sudo`:

```sh
./tiny-player/install.sh
```

The installer uses the fixed location `~/.local/tiny-player.app`, creates a launcher symlink at `~/.local/bin/tiny-player`, and adds a desktop menu entry. To update, close Tiny Player, extract the new bundle into a fresh directory, and run its installer without arguments. It replaces the application, refreshes the launcher, desktop entry and icons, and restores the previous installation if an update fails. User settings and caches are preserved.

To build the prebuilt bundle yourself, set up Docker on an x86_64 Linux host and run the following from the repository root:

```sh
./scripts/package-linux.sh
```

By default, the tar.gz and AppImage with their SHA256 files, an AppImage `.zsync` file, and the build manifest are written to `dist/` from the same audited payload. See the [Linux packaging guide](docs/linux-packaging.md) for details.

#### AppImage

Alternatively, download `tiny-player-<version>-linux-x86_64.AppImage` and its `.sha256` file from the same release. Replace `<version>` with the downloaded version:

```sh
sha256sum --check "tiny-player-<version>-linux-x86_64.AppImage.sha256"
chmod +x "tiny-player-<version>-linux-x86_64.AppImage"
./tiny-player-<version>-linux-x86_64.AppImage
```

Without FUSE, use extraction mode:

```sh
./tiny-player-<version>-linux-x86_64.AppImage --appimage-extract-and-run
```

The static musl runtime does not require `libfuse2`, but normal AppImage mounting still requires working FUSE. The application still requires **glibc 2.39 or later** and the same host Vulkan loader/driver, audio configuration, fonts, Wayland/X11 session and desktop portal support described above. Software decoding still requires Vulkan for rendering; AppImage does not bundle GPU drivers or bypass portal requirements.

AppImages embed GitHub Release update information and include a matching `.zsync` file for external AppImageUpdate tools. Close Tiny Player before updating or manually replacing the AppImage. Double-click launching and automatic desktop menu installation depend on the desktop environment. AppImage and tar.gz builds share the existing user settings and cache locations; settings are not stored beside the AppImage.

### Windows Installer and Portable ZIP

For **Windows 10 22H2 / Windows 11 x64 (64-bit Intel/AMD)**, choose a package from [the latest GitHub release](https://github.com/Clwury/tiny-player/releases/latest) and verify the download with its matching `.sha256` file. Both packages are unsigned.

- **Installer** Run `tiny-player-<version>-windows-x86_64-setup.exe` to install for your account. Launch Tiny Player from the Start menu or the optional desktop shortcut. Close the app and run the new installer to upgrade. To uninstall, find Tiny Player under Apps in Windows Settings.
- **Portable ZIP** Extract the entire `tiny-player-<version>-windows-x86_64.zip` archive and double-click `tiny-player.exe`. Keep the directory together when moving it, including the DLLs and `share/` resources.

Both formats share settings and caches in your Windows user profile.

Building the bundle requires the Rust MSVC toolchain (1.100 or later), Visual Studio 2022 C++ x64 Build Tools, the Windows SDK, and 64-bit Python 3.12. Run the following in PowerShell from the repository root:

```powershell
.\scripts\package-windows.ps1
```

The script prepares native dependencies and Inno Setup 6, then writes the application directory, ZIP, EXE installer and matching SHA-256 files to `dist/`. Use `-PortableOnly` for the portable bundle alone. See the [Windows packaging guide](docs/windows-packaging.md) for offline builds and validation.

### macOS App and Source Build

For **Apple Silicon Macs running macOS 13 or later**, download a package and its matching `.sha256` file from [GitHub Releases](https://github.com/Clwury/tiny-player/releases/latest). Check the signing status in the release notes. Run this command in the folder containing both files and confirm that it reports `OK` for your package.

```sh
shasum -a 256 -c tiny-player-*-macos-arm64.*.sha256
```

- **DMG** Open `tiny-player-<version>-macos-arm64.dmg`, drag `Tiny Player.app` onto the Applications shortcut, then eject the disk image once copying finishes.
- **ZIP** Extract `tiny-player-<version>-macos-arm64.zip` and move the entire `Tiny Player.app` to Applications.

#### If Apple can’t verify that Tiny Player is free of malware

Releases marked `ad-hoc` use an ad hoc signature and lack Apple notarization. On first launch, macOS may show this alert or say it can’t verify the developer. If you downloaded the package from this project’s GitHub Releases page and verified its SHA-256 checksum, you can open it with these steps.

1. Click **Done** to dismiss the alert and keep the app.
2. Go to **System Settings → Privacy & Security**, scroll down to **Security**, and click **Open Anyway** for Tiny Player. If you see **Open** first, click it to reveal **Open Anyway**.
3. Authenticate if prompted and confirm that you want to open the app. You can then double-click this version to launch it.

**Open Anyway** is usually available for about an hour after you try to open the app. If the button has disappeared, double-click Tiny Player again and return to Privacy & Security. See [Apple Support](https://support.apple.com/guide/mac-help/mh40616/mac).

Alternatively, after verifying the download, run this command in Terminal to remove only the download quarantine attribute from `Tiny Player.app` and its contents. Then reopen the app.

```sh
xattr -dr com.apple.quarantine "/Applications/Tiny Player.app"
```

#### Build the macOS app from source

Install Rust 1.100 or later, Xcode Command Line Tools, pkg-config and FFmpeg 8.1 or 9.x with VideoToolbox enabled. Run these commands from the repository root to install the native dependencies with Homebrew and start the app.

```sh
brew install pkgconf ffmpeg
cargo run --locked --bin tiny-player
```

Auto tries VideoToolbox first and falls back to software decoding. Metal samples native 8-bit and 10-bit video planes and supports HDR10, HLG and Dolby Vision Profile 5. Highlights use available EDR headroom or map to SDR. Profiles 7 and 8 use the compatible base layer without FEL reconstruction. See [macOS playback and tests](docs/gpui-video-macos.md).

To package the app, install Python 3.11 or later and run `bash scripts/package-macos.sh` from the repository root. The script builds its own FFmpeg, uses ad hoc signing by default and writes the DMG, ZIP and their SHA-256 files to `dist/`. See [macOS packaging](docs/macos-packaging.md) for signing, notarization and CI.

### Running from Source

The workspace contains the root `tiny-player` application, the
[`tiny-playback` engine](crates/tiny-playback) and [`tiny-video-color`](crates/video-color). Playback pages and Emby integration
stay in the application. See [the engine boundary](docs/playback-engine.md) for
module ownership and build details. The engine has no GPUI dependency; the application
adapts its video and subtitle pixels for display. Run `cargo test --workspace --locked` to test
the workspace, or `cargo test -p tiny-playback --locked` for engine tests.
The full Linux test suite also requires `dbus-daemon`; inhibition tests use a private bus and a headless Wayland test server without a desktop session.

Application UI ownership and repeatable boundary checks are documented in
[Application UI boundaries](docs/application-ui-boundaries.md). The original spec,
audit, and migration record are kept under `docs/refactors/application-ui-business/`.

After cloning the repository, prepare the following dependencies for Linux development:

- Stable Rust 1.100 or later, C/C++ build tools, Clang/libclang, and pkg-config.
- FFmpeg 8.1 or 9.x, libplacebo 7.x, and their development headers.
- Vulkan headers, a loader, and a GPU driver, along with ALSA, Wayland/X11, and other dependencies listed in [PKGBUILD](PKGBUILD).

FFmpeg 9 can create internally synchronized Vulkan queues. These require libplacebo
API 365 or later with the queue import fixes. Both release bundles use
[libplacebo v7.387.0](https://github.com/haasn/libplacebo/releases/tag/v7.387.0).
To prepare that version locally on Linux, run

```sh
python3 -B scripts/prepare-linux.py
```

This requires Python 3 with Jinja2, Git, Ninja, shaderc and LittleCMS development packages. It builds
libplacebo under `target/linux-native/` and generates the ignored `.cargo/config.toml`
so Cargo uses matching headers and runtime libraries. If Meson is missing, its
pinned source release is downloaded locally. Existing unrelated Cargo configuration
is preserved. System libraries are not replaced. Use `cargo run --release --locked`
to launch optimized builds with this local environment.

Run from the repository root:

```sh
cargo run --locked
```

To build an optimized version:

```sh
cargo build --release --locked
./target/release/tiny-player
```

For Windows development, meet the Windows build requirements above, then prepare the dependencies and local Cargo configuration:

```powershell
.\scripts\package-windows.ps1 -Mode Prepare
cargo run --locked
```

Use `--client-name "My Player"` or `--client-name=MyPlayer` to set the name reported
to Emby. On macOS, double-clicking the app uses the [`client-name` string in
Info.plist](docs/macos-packaging.md#自定义-emby-客户端名称). A valid command-line
value takes precedence. The default is `Tiny Player`.

```sh
cargo run --locked -- --client-name "My Player"
```

## Playback Controls and Keyboard Shortcuts

These shortcuts are active when the playback page has keyboard focus:

The keyboard and information icons to the right of the cache speed toggle keyboard and gamepad shortcut help and playback information. Both overlays share the same position; opening either closes the other. Keys appear as italic tags with a translucent accent color background. Key combinations use `-`, and alternative keys for the same action appear in separate tags with `/` between them. Descriptions follow the interface language.

The wheel adjusts volume over the top-right icons and overlays whose content fits. When overlay content exceeds the visible height, the wheel scrolls the content without changing volume, including at the scroll boundaries.

| Key | Action |
| --- | --- |
| `Space` / `P` | Play / pause |
| `f` | Toggle fullscreen |
| `Esc` | Close the episode list if open; otherwise exit fullscreen, or return to media details when windowed |
| `←` / `→` | Seek backward / forward 5 seconds |
| `↓` / `↑` | Seek backward / forward 60 seconds |
| `j` / `Shift` + `J` | Cycle to the next / previous subtitle track, including Off |
| `v` | Show / hide subtitles while keeping the selected track |
| `#` | Cycle audio tracks, including Off (usually `Shift` + `3`) |
| `<` / `>` | Previous / next playlist episode (usually `Shift` + `,` / `.`) |
| `Enter` | Next playlist episode |
| `F8` | Show / hide the playlist (episode list) |
| `9` / `/` | Decrease volume by 2 percentage points |
| `0` / `*` | Increase volume by 2 percentage points |
| `M` | Mute / unmute |
| `[` | Divide playback speed by 1.1 |
| `]` | Multiply playback speed by 1.1 |
| `{` / `}` | Halve / double playback speed (usually `Shift` + `[` / `]`) |
| `Backspace` | Reset playback speed to 1× |
| `R` / `T` | Move subtitles up / down by 1% of the displayed video height |
| `Shift` + `F` / `Shift` + `G` | Decrease / increase subtitle scale by 0.1× |
| `I` | Show / hide playback information |

Playback speed ranges from **0.25× to 4×**. Volume shortcuts also support the numeric keypad's divide and multiply keys. Holding a volume, speed, or subtitle size adjustment key repeats the adjustment. Holding an arrow key repeats seeking: left and right seek 5 seconds per repeat, while up and down seek 60 seconds per repeat. Playback, fullscreen, mute, subtitle and playlist visibility, track switching, and episode switching run once per press. Episode switching stops at the first and last playlist entries without wrapping.

The current playback speed appears in the upper-left corner for two seconds after each adjustment.

Subtitle size starts at the value in Playback settings. The shortcuts scale text and bitmap subtitles on the current playback page within **0.5× to 3×**. The current scale appears in the upper-left corner for two seconds after each shortcut press.

After a successful subtitle or audio track change through a shortcut or menu, “Subtitles: track name” or “Audio: track name” appears beside the Back button in the theme accent color for two seconds. Further changes update the name and restart the timer. Disabling a track displays Off.

Mouse controls over the playback area:

| Action | Effect |
| --- | --- |
| Double-click the video with the left mouse button | Toggle fullscreen |
| Right-click the video | Play / pause |
| Scroll up / down | Increase / decrease volume |
| Click or drag the progress bar | Seek to the selected position |

Seeking while paused displays the frame at the selected position and keeps playback paused. Seeking to the video end displays the final frame and finishes loading. Resuming continues from the current position.

In fullscreen, mouse movement anywhere in the playback area reveals the controls. They hide after one second without movement, except while hovering over the controls or top-right icons, dragging the progress bar, or viewing the episode list.

### Gamepad Playback Controls

Gamepads are detected automatically on the playback page. The active playback window accepts input from the first controller used, until that controller disconnects. On Steam Deck, add Tiny Player to Steam and use a standard gamepad layout in Steam Input.

| Button (Deck / Xbox layout) | Action |
| --- | --- |
| A | Play / pause |
| B | Close the episode list, track/cache menu, or information/shortcut overlay; otherwise return to media details |
| ← / → | Seek backward / forward 5 seconds |
| ↓ / ↑ | Lower / raise volume by 2 percentage points |
| LB / RB | Seek backward / forward 60 seconds |
| X | Toggle mute |
| Y | Toggle playback information |
| Menu / Start | Toggle fullscreen |
| View / Select | Show / hide playback controls |
| LT / RT | Decrease / increase playback speed |
| L3 | Reset playback speed to 1× |
| R3-↑ / R3-↓ | Hold R3 to raise / lower subtitle position |
| R3-← / R3-→ | Hold R3 to decrease / increase subtitle scale by 0.1× |

L3 / R3 refer to clicking the left / right stick, and arrows refer to the D-pad. The playback shortcut overlay also includes the full gamepad button reference. After gamepad button input, gamepad help appears above keyboard help for the current playback page.

Seeking and volume repeat while held; other actions require a new press. Input stops when the window loses focus or playback closes. Playback controls remain visible for three seconds after gamepad actions. B closes open menus; their item selection and media browsing continue to use the existing mouse/keyboard interface. Keyboard shortcuts retain their existing mappings.

Linux source builds also require the libudev development package (`libudev-dev` on Ubuntu; `systemd-libs` on Arch). The user session must have access to the controller's `/dev/input/event*` device.

## License

This project is licensed under the **GNU General Public License v3.0 or later (GPL-3.0-or-later)**. See [LICENSE](LICENSE) for the full terms. Third-party dependencies retain their respective licenses.

## Acknowledgments

Thanks to the following projects and applications for their foundations, implementation references, and design inspiration:

- [Zed](https://github.com/zed-industries/zed) / [GPUI](https://github.com/zed-industries/gpui)
- [gpui-kit](https://github.com/longbridge/gpui-kit)
- [Plays](https://github.com/velocityzen/Plays)
- [Tsukimi](https://github.com/tsukinaha/tsukimi)
- [mpv](https://github.com/mpv-player/mpv)
- [Lenna](https://lennaapp.github.io/)

icons come from [lige47/lige_icon (离歌图标库)](https://github.com/lige47/lige_icon)
