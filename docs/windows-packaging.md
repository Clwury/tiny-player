# Windows x64 安装包和便携包

使用 `x86_64-pc-windows-msvc` 构建。EXE 安装包和 ZIP 便携包来自同一个通过 PE
依赖检查的目录，包括 `tiny-player.exe`、运行时 DLL、资源、许可证和校验清单。
两种格式共用用户目录中的配置和缓存。

## 构建条件

- Windows x64，Rust MSVC 工具链 1.100 或更高版本（CI 使用 1.100.0）。
- Visual Studio 2022 C++ x64 工具或 Build Tools，Windows SDK（本次为 10.0.26100.0）。
  SDK 的 `rc.exe` 和 `fxc.exe` 分别用于应用资源和 GPUI release shader。
- **64 位 Python 3.12**。工具依赖使用锁定的 CPython 3.12 wheel。
- 首次完整打包需要网络，下载缓存就绪后可使用 `-Offline`。

```powershell
.\scripts\package-windows.ps1

# 只生成便携目录、ZIP 及其 SHA-256 文件
.\scripts\package-windows.ps1 -PortableOnly
```

脚本会自动查找已安装的 Python 3.12 x64：Python launcher 列出的解释器、PATH、
标准安装目录，以及本机已有的 Codex 工具运行时。找到后会输出实际解释器路径；
不会自动安装 Python，也不会执行指向 Microsoft Store 的占位命令。
如需指定其他解释器，使用 `-Python` 传入**本机实际存在的 `python.exe` 路径**。
`C:\Python312\python.exe` 不是固定安装位置，不应直接复制使用。

脚本自动定位 Visual Studio 并加载 x64 开发环境，所有下载、SDK 和构建缓存放在
`target/`，不安装全局 Python 包或系统级 MSYS2。不要设置覆盖项目配置的
`RUSTFLAGS`、`CARGO_ENCODED_RUSTFLAGS` 等环境变量。

完整打包会按 `packaging/windows/native-lock.json` 中的 URL 和 SHA-256 下载
Inno Setup 6.7.1 和兼容 6.5 及以上版本的简体中文语言文件，缓存到
`target/windows-x86_64/downloads/`。每次打包在临时目录以便携模式展开编译器，
调用 `ISCC.exe` 编译 [tiny-player.iss](../packaging/windows/tiny-player.iss)。
`-PortableOnly`、`Prepare`、`Check`、`Test` 和 `Clippy` 都会跳过安装器依赖。
首次生成安装包时请在线运行完整打包命令，以便后续离线构建。

原生依赖由 `packaging/windows/native-lock.json` 固定 URL、版本和 SHA256：

- FFmpeg-Builds 9.0 分支的 [LGPL shared 月度构建](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-10-31-12-59) `n9.0.2-39-g7adfbe40dc`。
- [MSYS2 UCRT64 libplacebo 7.387.0-1](https://packages.msys2.org/packages/mingw-w64-ucrt-x86_64-libplacebo) 及匹配的 Vulkan、shaderc、色彩管理等依赖。
- Vulkan headers、Vulkan loader 和 SPIRV-Cross 同步到 SDK 1.4.363.0 批次
  （MSYS2 包版本 `1~1.4.363.0-1`），SPIRV-Tools 为 `3~1.4.363.0-1`。
- libclang 18.1.1，用于项目和 ffmpeg-sys-next 的 bindgen。

GitHub Actions 的 Windows 作业从发布检查取得 FFmpeg `n9` 系列最新稳定标签，按主次版本
选择相应的 BtbN 发行分支。作业下载此分支的最新 **x64 LGPL shared** 包及上游
`checksums.sha256`，核对 SHA256 和 SDK 版本所属分支，再生成 `target/windows-x86_64/native-lock.json`。
环境变量 `TINY_WINDOWS_NATIVE_LOCK` 指定本次构建使用的依赖清单，不修改仓库中锁定的
本地开发版本。工具和 MSYS2 依赖继续固定；运行时清单记录实际 FFmpeg 版本、SHA256
和源码位置，随安装包和 ZIP 保存。Cargo 缓存按 FFmpeg SHA256 区分，避免复用旧头文件的绑定。
流程不依赖旧每日构建地址或长期归档。整体发布步骤见 [Linux 打包说明](linux-packaging.md#github-actions-发布)。

Rust 应用仍使用 MSVC。对原生 DLL 的 C ABI，脚本从导出表生成 `.def`，再通过
MSVC `lib.exe` 生成导入库，并正确标记数据导出；不链接 MinGW 静态库，也不引入
MinGW CRT 头文件。FFmpeg 的头文件和 DLL 来自同一归档。生成的 pkg-config 文件
指向项目内 SDK，满足 `crates/tiny-playback/build.rs` 的版本检查。

## 使用 cargo run 开发

首次在 Windows 检出项目后，先准备原生依赖和本地 Cargo 配置，无需先构建 release 包：

```powershell
.\scripts\package-windows.ps1 -Mode Prepare
cargo run
```

已经下载过依赖时可用 `-Mode Prepare -Offline`。打包脚本的其他模式也会完成此准备。
准备后可在新的 PowerShell 窗口直接执行 `cargo run`、`cargo check --workspace`、
`cargo test --workspace --locked`。脚本的 Check、Test 和 Clippy 模式均检查两个 crate。

准备流程生成未纳入 Git 的 `.cargo/config.toml`，让 Cargo 在编译依赖之前就获得
`FFMPEG_DIR`、pkg-config、libclang 和头文件搜索路径，避免 `ffmpeg-sys-next`
错误地回退到未安装的 vcpkg。Windows runner 会为运行程序和测试临时添加 SDK 的
DLL 路径，不修改系统 PATH。不要只在主项目的 `build.rs` 里设置这些变量：
依赖的构建脚本在此之前就可能已运行。

移动源码目录或删除 `target/` 后，请重新运行准备命令。本地配置含机器路径，
不会随 Git 影响 Linux 构建。已有手写 `.cargo/config.toml` 或 `.cargo/config`
时准备流程会提示处理冲突，不会覆盖它们。

## 输出

以下路径中的 `<version>` 由 `Cargo.toml` 中的应用版本自动生成：

```text
dist/
  tiny-player-<version>-windows-x86_64/
    tiny-player.exe
    *.dll
    share/tiny-player/assets/
    licenses/
    build-info/
    manifest.json
    README.txt
  tiny-player-<version>-windows-x86_64.zip
  tiny-player-<version>-windows-x86_64.zip.sha256
  tiny-player-<version>-windows-x86_64-setup.exe
  tiny-player-<version>-windows-x86_64-setup.exe.sha256
```

脚本先生成所选格式及其 SHA-256 文件，再将结果移入 `dist/`。同版本重复打包时，
旧目录会加上 `.previous-时间戳` 后缀。安装包和 ZIP 均未签名。

## 安装、升级与卸载

- 运行 `*-setup.exe`，选择简体中文或英文。安装器以当前用户权限运行，默认安装到
  `%LOCALAPPDATA%\Programs\Tiny Player`，创建开始菜单快捷方式，桌面快捷方式可选。
- 关闭 Tiny Player 后运行新版安装包。固定的 `AppId` 让安装器沿用上次的目录，
  覆盖程序文件并更新 Windows 中的版本记录。应用显示版本和文件名保留 `-rc.6` 等预发布标记。
- 在 Windows 设置的“应用”中卸载 Tiny Player。卸载程序位于安装目录的 `uninstall/` 子目录，
  用户配置与缓存位于程序目录之外。
- 使用 ZIP 时，完整解压后双击根目录的 `tiny-player.exe`。移动时复制整个目录。

## 运行条件与检查

面向 Windows 10 22H2 / Windows 11 x64。GPUI 使用 Direct3D 11；视频处理仍使用 Vulkan。
包内包含 Vulkan loader，显卡 Vulkan 驱动必须由用户系统提供。
默认优先尝试 Vulkan 硬解，并在不可用或打开失败时回退软件解码（`TINY_HWDEC=auto`）。
`TINY_HWDEC=off` 可强制软件解码；`TINY_HWDEC=force-vulkan` 强制 Vulkan 硬解并禁止软解回退。
软件解码后的常见 YUV 帧也经过 libplacebo，因此仍需 Vulkan。
播放窗口默认尝试 [D3D11 与 Vulkan 共享纹理](gpui-video-win32.md)，在同一显卡上使用共享 NT 句柄和栅栏。
播放统计显示 `Vulkan → D3D11` 时使用硬解直通。设置 `TINY_PLAYER_D3D11_SHARED=0` 可单独关闭纹理共享。
从旧版 SDK 升级时先在线运行一次 `-Mode Prepare`，为 `libplacebo-387.dll` 重新生成导入库。

打包程序递归检查 PE 的普通导入、延迟导入和转发导出，拒绝非 x64 二进制或缺失
非系统 DLL。只有明确列出的 Windows 系统 DLL/API set 可不随包携带。
Rust 的 MSVC 运行库静态链接；原生多媒体库动态链接。

```powershell
# 只检查，不打包
.\scripts\package-windows.ps1 -Offline -Mode Check

# 对所有 target 做严格 Clippy 检查
.\scripts\package-windows.ps1 -Offline -Mode Clippy

# 运行测试，包括磁盘缓存并发读写和移动后资源查找
$env:TINY_TEST_LIBPLACEBO = '1' # 可选：在有 Vulkan 驱动的机器启用真实 GPU 测试
.\scripts\package-windows.ps1 -Offline -Mode Test

# 定位单项测试（输出测试日志）
.\scripts\package-windows.ps1 -Offline -Mode Test -TestFilter libplacebo_tone_maps

# 使用已生成的 release exe 重新收集、审计和打包
.\scripts\package-windows.ps1 -Offline -SkipBuild
```

验收时将完整目录复制到带空格或中文的其他路径，从无关工作目录启动，清除开发库
搜索路径，验证界面资源和日志，再测试播放及磁盘缓存。PE 检查不代替显卡实测。
文件日志默认关闭。在“常规 → 播放诊断”开启“播放调试日志”后，播放 `DEBUG` 及以上级别（`DEBUG`、`INFO`、`WARN`、`ERROR`）的原始消息、
状态和错误详情写入 `%LOCALAPPDATA%\tiny-player\logs\playback-debug.log`，每次新播放覆盖主日志文件。
`TINY_LOG_FILE` 仅覆盖路径，设为空字符串可禁止文件日志；不会绕过开关或模块／级别过滤。
详见[播放调试日志](settings.md#播放调试日志)。

校验已搬移的目录（包括 manifest 内每个文件的 SHA256），请将 `<version>` 替换为实际包版本号：

```powershell
# 使用上次构建记录的实际解释器路径
$native = Get-Content .\target\windows-x86_64\paths.json -Raw | ConvertFrom-Json
& $native.python packaging\windows\bundle.py --verify "D:\播放器\tiny-player-<version>-windows-x86_64"
```

GitHub Actions 在 Windows 上核对两个下载文件的 SHA-256，再运行
[安装测试](../packaging/windows/smoke_test.py)。测试在包含中文和空格的临时路径下
静默安装，检查当前用户的卸载记录和快捷方式，修改一个文件后重新安装并验证修复，
两次都逐个比对安装文件和 ZIP 内容，最后卸载。发布作业在上传 GitHub Release 前再次校验
两个包的 SHA-256。图形界面和实际播放需要在有显卡驱动的 Windows 机器上验收。
