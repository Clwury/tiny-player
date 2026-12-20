# Tiny Player

[English](README.md) | 简体中文

Tiny Player 是使用 Rust 和 GPUI 构建的原生 Emby 桌面客户端，支持 Linux、Windows 和 macOS。播放器使用 FFmpeg 解码，Linux 和 Windows 通过 Vulkan 与 libplacebo 渲染，macOS 使用 GPUI Metal 显示 SDR 与 HDR 视频。

## 功能

- **多服务器管理**：添加、编辑和切换 Emby 服务器，显示服务器图标及媒体数量。
- **媒体库浏览**：电影与剧集海报、搜索、收藏、继续观看，以及季和单集选择。
- **影片详情**：展示影片 Logo、简介、评分、时长、上映日期、分辨率与动态范围信息。
- **播放与选轨**：选择视频版本、音轨和字幕，设置语言偏好，同步播放进度。
- **视频处理** 支持全平台软件解码、macOS VideoToolbox 与 Metal EDR、Linux VA-API，以及 Linux 和 Windows 的 Vulkan 硬解与 HDR 色调映射。硬解能力取决于显卡、驱动和视频编码。
- **播放体验**：全屏、倍速、字幕大小和位置调整、播放信息面板，以及可配置的内存和磁盘缓存。
- **字幕外观**：文字字幕的颜色、描边开关与背景预设，并记住字幕大小和垂直位置；位图字幕保留原始样式，仅应用大小、位置与时序。
- **手柄播放快捷操作**：标准手柄按键支持暂停、跳转、音量、倍速、字幕大小和位置调整以及返回详情。
- **播放时保持唤醒** 播放视频时请求阻止系统空闲和显示器休眠。暂停、因缓冲暂停、播放结束或关闭播放器时释放请求。

## 应用截图

![Tiny Player 影片详情与剧集选择](docs/tiny-player-1.png)

![Tiny Player 视频播放与控制面板](docs/tiny-player-2.png)

## 系统要求

| 平台 | 运行要求 |
| --- | --- |
| Linux 预编译包 | x86_64 GNU/Linux，glibc 2.39 或更新版本，Wayland 或 X11 桌面会话 |
| Windows 安装包和便携包 | Windows 10 22H2 / Windows 11 x64，支持 Direct3D 11 的显卡与驱动 |
| Linux 和 Windows 视频处理 | 软件解码和硬件解码都需要 Vulkan 驱动 |
| macOS 应用包 | Apple Silicon，macOS 13 或更新版本。包内自带 FFmpeg，无需 Vulkan 或 libplacebo |

Linux 包还需要与 Ubuntu 24.04 或更新版本兼容的宿主 `libva.so.2`、`libva-drm.so.2` 和 `libdrm.so.2`。需要对应系统驱动和设备访问权限；可用 `TINY_VAAPI_DEVICE=/dev/dri/renderD128` 指定设备。用户设置的“自动”在 Linux NVIDIA 上按 Vulkan → VA-API 映射 Vulkan → 软件解码尝试，其他 Linux GPU 交换前两项；Windows 保持 Vulkan → 软件解码。开发设置保留“强制 VA-API（回传内存）”，其“自动”也在软解之前保留回传候选；环境变量 `TINY_HWDEC=vaapi` 和 `auto-copy` 分别选择这两种开发模式。详见[解码设置](docs/settings.md)和[真机验证](docs/playback-engine.md)。
性能路径选择“强制 VA-API（映射 Vulkan）”，或设置 `TINY_HWDEC=vaapi-vulkan`，通过 DMA-BUF 直接映射 NV12/P010 GPU 帧，省去解码 YUV 帧的 CPU 回传与上传。需要驱动支持 Vulkan 外部内存、DRM modifier 和同步；强制模式失败明确报错，可在开发设置切回回传模式。

Linux 上默认尝试通过 DMA-BUF 直接采样 libplacebo 的 BGRA8 输出。窗口与渲染器须使用同一块 GPU 和同一 Vulkan 驱动，支持对应的外部内存和时间线信号量。在播放信息的 **Display → Video Path** 可查看实际路径。硬解直通时，`DRM PRIME → DMA-BUF` 和 `Vulkan → DMA-BUF` 可避免视频像素整帧往返 CPU。软件解码仍需上传 YUV。设备不兼容时自动使用 CPU BGRA。启动前设置 `TINY_PLAYER_DMABUF=0` 可强制使用原有输出。详见 [Linux 视频输出](docs/gpui-video-dmabuf.md)。

Windows 上默认尝试由 Vulkan 直接写入 GPUI 的 D3D11 共享纹理。两端须使用同一块显卡，支持 Win32 共享纹理和栅栏。播放信息 **Display → Video Path** 显示 `Vulkan → D3D11` 时，应用无需在 CPU 上中转整帧视频像素。`CPU YUV → D3D11` 仍需上传解码数据。设备不兼容时回退到 CPU BGRA。启动前设置 `TINY_PLAYER_D3D11_SHARED=0` 可关闭共享。详见 [Windows 视频输出](docs/gpui-video-win32.md)。

Linux 预编译包包含 FFmpeg、libplacebo 及部分依赖，系统还需提供 Vulkan loader、ALSA 及音频配置、Fontconfig、FreeType、字体、XKB 键盘数据、系统 CA 证书，以及与 Ubuntu 24.04（GCC 13）或更新版本兼容的 GCC/C++ 运行库。glibc 2.39 是预编译包的运行基线，其他方式构建时以构建环境和依赖要求为准。

Windows 安装包和便携包均包含多媒体依赖与 Vulkan loader，显卡的 Vulkan 驱动由系统提供。运行应用无需安装 Rust、Python、Visual Studio 或 FFmpeg。

Linux 播放时会在支持 idle-inhibit 协议的 Wayland 窗口上建立空闲抑制，并单独向 `xdg-desktop-portal` 申请会话空闲与睡眠抑制。会话空闲请求失败时尝试 `org.freedesktop.ScreenSaver`，睡眠请求失败时尝试 logind；睡眠抑制失败不影响已成功的空闲抑制。会话级抑制可在切换工作区后继续生效，仅有 Wayland 窗口级抑制时则取决于窗口可见性。各机制均不可用时会记录日志，播放仍继续。手动锁屏与用户主动触发的睡眠由系统控制。

文件日志默认关闭。在两种设置窗口的“常规 → 播放诊断”开启“播放调试日志”，即可立即记录播放 DEBUG 及以上级别（DEBUG、INFO、WARN、ERROR）的原始消息、状态和错误详情，界面显示保存位置。每次开始新播放时覆盖主日志文件，暂停、继续和跳转进度保留当前记录。不收集其他模块的浏览和服务器 API 日志。详见[日志设置](docs/settings.md#播放调试日志)。

## 安装

### Arch Linux

使用仓库中的 [PKGBUILD](PKGBUILD) 构建并安装：

```sh
sudo pacman -S --needed base-devel git
git clone https://github.com/Clwury/tiny-player.git
cd tiny-player
makepkg -si
```

`makepkg` 会安装声明的构建和运行依赖。安装后可从桌面应用菜单启动，也可运行：

```sh
tiny-player
```

### Linux 预编译包

适用于 **x86_64（64 位 Intel/AMD）GNU/Linux，要求 glibc 2.39 或更新版本**。前往 [GitHub 最新发布页](https://github.com/Clwury/tiny-player/releases/latest)下载 `tiny-player-<version>-linux-x86_64.tar.gz`。

解压完整归档后运行。请将 `<version>` 替换为所下载包的实际版本号：

```sh
tar -xzf "tiny-player-<version>-linux-x86_64.tar.gz"
./tiny-player/bin/tiny-player
```

也可安装到当前用户目录，无需 `sudo`：

```sh
./tiny-player/install.sh
```

安装位置固定为 `~/.local/tiny-player.app`，同时创建 `~/.local/bin/tiny-player` 启动链接和桌面菜单项。更新时关闭应用，将新版解压到新目录，再直接运行其中的安装脚本，无需传入参数。脚本自动替换应用、更新启动链接、桌面入口和图标，更新失败时恢复原安装，用户配置与缓存保留。

需要自行生成预编译包时，在 x86_64 Linux 主机上准备 Docker，并在仓库根目录运行：

```sh
./scripts/package-linux.sh
```

默认复用同一已审计 payload，同时将 tar.gz、AppImage、各自的 SHA256 校验文件、AppImage `.zsync` 文件和构建清单输出到 `dist/`。更多信息见 [Linux 打包说明](docs/linux-packaging.md)。

#### AppImage

也可从同一发布页下载 `tiny-player-<version>-linux-x86_64.AppImage` 及其 `.sha256` 文件。请替换为实际版本号：

```sh
sha256sum --check "tiny-player-<version>-linux-x86_64.AppImage.sha256"
chmod +x "tiny-player-<version>-linux-x86_64.AppImage"
./tiny-player-<version>-linux-x86_64.AppImage
```

无 FUSE 时使用解压运行模式：

```sh
./tiny-player-<version>-linux-x86_64.AppImage --appimage-extract-and-run
```

静态 musl runtime 无需 `libfuse2`，但正常挂载 AppImage 仍需要可用的 FUSE。应用仍要求 **glibc 2.39 或更新版本**，并依赖上述宿主 Vulkan loader/驱动、音频配置、字体、Wayland/X11 会话与桌面 portal 支持。软件解码仍需要 Vulkan 渲染；AppImage 不包含显卡驱动，也不绕过 portal 要求。

AppImage 内嵌 GitHub Release 更新信息，并提供同名 `.zsync`，供外部 AppImageUpdate 工具执行差量更新。更新或手动替换 AppImage 前请关闭 Tiny Player。双击启动和自动安装桌面菜单取决于桌面环境。AppImage 与 tar.gz 共用原有用户配置与缓存路径，不将配置存放在 AppImage 旁。

### Windows 安装包和便携包

适用于 **Windows 10 22H2 / Windows 11 x64（64 位 Intel/AMD）**。在 [GitHub 发布页](https://github.com/Clwury/tiny-player/releases/latest) 选择一种格式，使用同名 `.sha256` 文件核对下载。两个包均未签名。

- **安装版** 运行 `tiny-player-<version>-windows-x86_64-setup.exe`，按向导为当前用户安装。可从开始菜单启动，也可选择创建桌面快捷方式。升级时关闭应用并运行新版安装包。卸载时在 Windows 设置的“应用”中找到 Tiny Player。
- **便携版** 完整解压 `tiny-player-<version>-windows-x86_64.zip`，双击 `tiny-player.exe`。移动时保留整个目录，包括 DLL 和 `share/` 资源。

两种格式共用 Windows 用户目录中的配置与缓存。

自行构建需要 Rust MSVC 工具链 1.100 或更高版本、Visual Studio 2022 C++ x64 Build Tools、Windows SDK，以及 64 位 Python 3.12。在仓库根目录的 PowerShell 中运行：

```powershell
.\scripts\package-windows.ps1
```

脚本会准备原生依赖和 Inno Setup 6，在 `dist/` 中生成应用目录、ZIP、EXE 安装包和各自的 SHA-256 文件。仅生成便携包时加 `-PortableOnly`。详见 [Windows 打包说明](docs/windows-packaging.md)。

### macOS 应用包与源码构建

适用于运行 **macOS 13 或更高版本的 Apple Silicon Mac**。从 [GitHub 发布页](https://github.com/Clwury/tiny-player/releases/latest) 下载安装包和同名 `.sha256` 文件，查看发布说明中的签名状态。在两个文件所在的目录运行以下命令，确认所选安装包的校验结果为 `OK`。

```sh
shasum -a 256 -c tiny-player-*-macos-arm64.*.sha256
```

- **DMG** 双击打开 `tiny-player-<version>-macos-arm64.dmg`，将 `Tiny Player.app` 拖到“应用程序”快捷方式上，复制完成后推出镜像。
- **ZIP** 解压 `tiny-player-<version>-macos-arm64.zip`，将整个 `Tiny Player.app` 移到“应用程序”文件夹。

#### 首次打开时提示“Apple 无法验证 Tiny Player 是否包含恶意软件”

发布说明标为 `ad-hoc` 的版本使用临时签名，未经 Apple 公证。macOS 也可能提示无法验证开发者。确认安装包来自本项目的 GitHub 发布页且 SHA-256 校验通过后，可按以下步骤打开。

1. 在提示框中点按**完成**，保留应用。
2. 前往**系统设置 → 隐私与安全性**（部分版本显示为“隐私与安全”），向下滚动到**安全性**，找到 Tiny Player 并点按**仍要打开**。如果这里显示的是**打开**，先点按它。
3. 按提示验证身份并确认打开。之后可直接双击启动这个版本。

“仍要打开”按钮通常在尝试打开应用后显示约一小时。如果按钮已消失，请再次双击 Tiny Player，然后返回上述设置页面。详见 [Apple 支持](https://support.apple.com/zh-cn/guide/mac-help/mh40616/mac)。

也可以在“终端”中运行以下命令，仅移除已核验的 `Tiny Player.app` 及其内容的下载隔离标记，然后重新打开应用。

```sh
xattr -dr com.apple.quarantine "/Applications/Tiny Player.app"
```

#### 从源码构建 macOS 应用

准备 Rust 1.100 或更高版本、Xcode Command Line Tools、pkg-config 和支持 VideoToolbox 的 FFmpeg 8.1 或 9.x。在仓库根目录运行以下命令，用 Homebrew 安装原生依赖并启动应用。

```sh
brew install pkgconf ffmpeg
cargo run --locked --bin tiny-player
```

默认先尝试 VideoToolbox，失败后回退软件解码。Metal 原生采样 8 位和 10 位双平面视频，支持 HDR10、HLG 与 Dolby Vision Profile 5。支持 EDR 的屏幕可显示更亮的高光，其他屏幕使用 SDR 色调映射。Profile 7/8 使用兼容基础层，不合成 FEL。详见 [macOS 播放与验证](docs/gpui-video-macos.md)。

如需打包，请准备 Python 3.11 或更高版本，在仓库根目录运行 `bash scripts/package-macos.sh`。脚本会自行构建 FFmpeg，默认使用临时签名，在 `dist/` 生成 DMG、ZIP 和各自的 SHA-256 校验文件。签名、公证和 CI 详见 [macOS 打包说明](docs/macos-packaging.md)。

### 从源码运行

工作空间包含根包 `tiny-player` 应用、[`tiny-playback` 播放引擎](crates/tiny-playback) 和 [`tiny-video-color` 色彩模块](crates/video-color)。
引擎不依赖 GPUI，通过普通 Rust 类型输出视频与字幕像素；GPUI 图像适配留在应用中。
播放页面与 Emby 集成保留在应用中，模块归属与构建细节见[播放引擎边界](docs/playback-engine.md)。
运行 `cargo test --workspace --locked` 测试整个工作空间，或使用
`cargo test -p tiny-playback --locked` 单独测试引擎。
Linux 的完整测试需要 `dbus-daemon`；播放抑制测试会启动隔离的测试总线和模拟 Wayland 服务，无需真实桌面会话。

应用 UI 的职责划分和可重复执行的边界检查见[应用 UI 模块边界](docs/application-ui-boundaries.md)。
原始规范、交付审计和迁移记录保存在 `docs/refactors/application-ui-business/`。

克隆仓库后，Linux 开发环境需要：

- Rust 稳定版 1.100 或更高版本、C/C++ 构建工具、Clang/libclang、pkg-config。
- FFmpeg 8.1 或 9.x、libplacebo 7.x，以及相应的开发头文件。
- Vulkan 头文件、loader 和显卡驱动，以及 ALSA、Wayland/X11 等依赖，完整列表见 [PKGBUILD](PKGBUILD)。

FFmpeg 9 可能创建内部同步 Vulkan 队列，需要包含队列导入修复的 libplacebo API 365 或更高版本。
Linux 与 Windows 发布包均使用 [libplacebo v7.387.0](https://github.com/haasn/libplacebo/releases/tag/v7.387.0)。
在 Linux 上执行以下命令可准备同一版本。

```sh
python3 -B scripts/prepare-linux.py
```

需要 Python 3 及 Jinja2、Git、Ninja、shaderc 和 LittleCMS 开发包。脚本在 `target/linux-native/` 下构建
libplacebo，并生成忽略提交的 `.cargo/config.toml`，让 Cargo 同时使用匹配的头文件和
运行库。缺少 Meson 时会下载固定版本源码到本地；已有的其他 Cargo 配置会保留，系统库
不会被替换。使用这套本地依赖时，通过 `cargo run --release --locked` 启动优化版本。

在仓库根目录运行：

```sh
cargo run --locked
```

构建优化版本：

```sh
cargo build --release --locked
./target/release/tiny-player
```

Windows 开发环境在满足上述 Windows 构建条件后，先准备依赖与本地 Cargo 配置：

```powershell
.\scripts\package-windows.ps1 -Mode Prepare
cargo run --locked
```

通过 `--client-name "自定义名称"` 或 `--client-name=自定义名称` 设置上报给 Emby 的客户端名称。
在 macOS 上，双击应用时会读取 [Info.plist 中的 `client-name`](docs/macos-packaging.md#自定义-emby-客户端名称)。
有效的命令行参数优先。没有有效设置时使用 `Tiny Player`。

```sh
cargo run --locked -- --client-name "My Player"
```

## 播放操作与快捷键

以下快捷键在播放页面获得键盘焦点时生效：

右上角缓存速度右侧的键盘图标可显示 / 隐藏键盘与手柄快捷键说明，信息图标可显示 / 隐藏播放信息。两个面板在同一位置显示，切换时自动关闭另一个；快捷键以半透明主题色背景的斜体标签显示，组合键用 `-` 连接，同一操作的多个按键各用独立标签，标签之间用 `/` 分隔，说明跟随界面语言。

说明内容无需滚动时，面板和右上角图标区域的滚轮可调整音量；内容超出可视高度时，面板内滚轮只滚动说明，滚到边界也不会改变音量。

| 按键 | 操作 |
| --- | --- |
| `Space` / `P` | 播放 / 暂停 |
| `f` | 切换全屏 |
| `Esc` | 优先关闭选集列表；否则全屏时退出全屏，非全屏时返回详情页 |
| `←` / `→` | 后退 / 前进 5 秒 |
| `↓` / `↑` | 后退 / 前进 60 秒 |
| `j` / `Shift` + `J` | 循环切换下一条 / 上一条字幕轨道（包含关闭） |
| `v` | 显示 / 隐藏字幕，保留当前字幕轨道 |
| `#` | 循环切换音频轨道（包含关闭，通常为 `Shift` + `3`） |
| `<` / `>` | 播放列表上一集 / 下一集（通常为 `Shift` + `,` / `.`） |
| `Enter` | 播放列表下一集 |
| `F8` | 显示 / 隐藏播放列表（选集列表） |
| `9` / `/` | 音量降低 2 个百分点 |
| `0` / `*` | 音量提高 2 个百分点 |
| `M` | 静音 / 取消静音 |
| `[` | 播放速度除以 1.1 |
| `]` | 播放速度乘以 1.1 |
| `{` / `}` | 播放速度减半 / 加倍（通常为 `Shift` + `[` / `]`） |
| `Backspace` | 恢复 1 倍速 |
| `R` / `T` | 上移 / 下移字幕，每次为视频显示高度的 1% |
| `Shift` + `F` / `Shift` + `G` | 缩小 / 放大字幕，每次调整 0.1× |
| `I` | 显示 / 隐藏播放信息面板 |

倍速范围为 **0.25–4 倍**。音量快捷键也支持数字小键盘的除号与乘号。长按音量、倍速或字幕大小调整键可连续调整。长按方向键可连续跳转，左右键每次跳转 5 秒，上下键每次跳转 60 秒。播放 / 暂停、全屏、静音、字幕或播放列表显示、轨道和上下集切换每次按下仅触发一次。播放列表首集和末集不会循环切集。

调整倍速时，播放页左上角会显示当前值，例如「播放速度：1.10×」。提示在最后一次调整后 2 秒自动消失。

字幕大小以「播放」设置中的值为起点，快捷键会即时缩放当前播放的文字和位图字幕，可调范围为 **0.5×–3.0×**。播放页左上角会显示当前缩放值，例如「字幕大小：1.10×」。每次使用缩放快捷键都会重新计时，提示在 2 秒后自动消失。

使用快捷键或菜单切换字幕、音轨成功后，返回按钮右侧以主题色显示“字幕：轨道名称”或“音轨：轨道名称”，2 秒后自动消失；连续切换会更新名称并重新计时。关闭轨道时显示“关闭”。

播放画面上的鼠标操作：

| 操作 | 效果 |
| --- | --- |
| 左键双击画面 | 切换全屏 |
| 右键单击画面 | 播放 / 暂停 |
| 滚轮上 / 下滚动 | 提高 / 降低音量 |
| 点击或拖动进度条 | 跳转到指定播放位置 |

暂停时跳转会显示目标位置的画面，并保持暂停；跳转到视频末尾时显示最后一帧并结束加载。恢复播放后从当前位置继续。

全屏时，鼠标在播放区域任意位置移动都会显示控制面板；停止移动 1 秒后自动隐藏。悬停在控制面板或右上角图标区域、拖动进度条或打开选集列表时保持显示。

### 播放页手柄操作

播放页自动检测手柄，只有播放窗口处于活动状态时才接收输入。首次操作的手柄取得控制权，断连后可切换其他手柄。Steam Deck 可将 Tiny Player 添加到 Steam，并在 Steam Input 中使用标准手柄布局。

| 按键（Deck / Xbox 布局） | 操作 |
| --- | --- |
| A | 播放 / 暂停 |
| B | 关闭选集列表、音轨/字幕或缓存菜单、播放信息或快捷键面板；没有面板时返回详情 |
| ← / → | 后退 / 前进 5 秒 |
| ↓ / ↑ | 音量降低 / 提高，每次 2 个百分点 |
| LB / RB | 后退 / 前进 60 秒 |
| X | 切换静音 |
| Y | 切换播放信息 |
| Menu / Start | 切换全屏 |
| View / Select | 显示 / 隐藏播放控制栏 |
| LT / RT | 降低 / 提高倍速 |
| L3 | 恢复 1 倍速 |
| R3-↑ / R3-↓ | 按住 R3，上移 / 下移字幕 |
| R3-← / R3-→ | 按住 R3，缩小 / 放大字幕，每次调整 0.1× |

L3 / R3 分别表示按下左 / 右摇杆，箭头表示方向键。播放页快捷键面板也提供完整手柄按键说明；收到手柄按键输入后，本次播放页会将手柄说明显示在键盘说明上方。

跳转和音量支持长按连发，其余操作每次按下触发一次。窗口失焦或离开播放页时停止接收输入，手柄操作后控制栏保留三秒。B 可关闭已打开的菜单；菜单条目选择和媒体浏览仍沿用现有鼠标/键盘交互。键盘快捷键保持原有映射。

Linux 源码构建还需要 libudev 开发包（Ubuntu 的 `libudev-dev`、Arch 的 `systemd-libs`），用户会话需要具备手柄 `/dev/input/event*` 设备的访问权限。

## License

本项目采用 **GNU General Public License v3.0 或更新版本（GPL-3.0-or-later）**，完整条款见 [LICENSE](LICENSE)。第三方依赖遵循各自的许可证。

## 致谢

感谢以下项目与应用提供的基础能力、实现参考和设计启发：

- [Zed](https://github.com/zed-industries/zed) / [GPUI](https://github.com/zed-industries/gpui)
- [gpui-kit](https://github.com/longbridge/gpui-kit)
- [Plays](https://github.com/velocityzen/Plays)
- [Tsukimi](https://github.com/tsukinaha/tsukimi)
- [mpv](https://github.com/mpv-player/mpv)
- [Lenna](https://lennaapp.github.io/)

图标来源于 [离歌图标库（lige47/lige_icon）](https://github.com/lige47/lige_icon)
