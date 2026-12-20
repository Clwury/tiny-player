Tiny Player for Windows x64

If you used the installer, launch Tiny Player from the Start menu. Close
the app and run a newer installer to upgrade. To uninstall, find Tiny
Player under Apps in Windows Settings.

For portable use, extract the entire ZIP and double-click tiny-player.exe.
Move or copy the whole directory together, including DLLs and share/.
Both packages work without administrator privileges, Rust, Python, Visual
Studio, a separate FFmpeg installation, or PATH changes.

Target: Windows 10 22H2 / Windows 11 x64 with current graphics drivers. The UI uses Direct3D;
video processing uses Vulkan. The Vulkan loader is included, but a working
Vulkan driver must be provided by your GPU vendor. Vulkan hardware decoding
additionally depends on the GPU/driver and codec. By default, the player tries
Vulkan hardware decoding and falls back to software if unavailable or opening
the hardware decoder fails (TINY_HWDEC=auto). Set TINY_HWDEC=off to use software
decoding, or TINY_HWDEC=force-vulkan to require Vulkan without software fallback.

Settings and playback caches are stored in your Windows user profile, not in
this directory. Moving the program does not move these settings.
Logs: %LOCALAPPDATA%\tiny-player\logs\tiny-player.log
Set TINY_LOG_FILE to override the log location (empty disables file logging).

This package is unsigned. It contains dynamically linked third-party libraries.
Licenses and source/build references are in licenses/ and build-info/.
manifest.json lists every payload file, its SHA256, and the audited DLL imports.

Project: https://github.com/Clwury/tiny-player
