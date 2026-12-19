# macOS 打包与发布

[本地脚本](../scripts/package-macos.sh)和 [GitHub Actions](../.github/workflows/macos.yml) 共用构建、重定位、签名与解包检查。参考了 [Plays 的 macOS 打包脚本](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/script/bundle-macos)和[签名流程](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/script/sign-macos)。

## 构建 arm64 DMG 和 ZIP

在 Apple Silicon Mac 上安装 Xcode Command Line Tools、Rust 1.100 或更新版本、Python 3.11 或更新版本、pkg-config。在项目根目录运行以下命令。

```sh
bash scripts/package-macos.sh
(cd dist && shasum -a 256 -c tiny-player-*-macos-arm64.dmg.sha256 tiny-player-*-macos-arm64.zip.sha256)
```

脚本从根目录 `Cargo.toml` 读取版本，用同一个已签名的 `Tiny Player.app` 在 `dist/` 下生成两种安装包，每种都有同名 `.sha256` 校验文件。

| 文件 | 安装方法 |
| --- | --- |
| `tiny-player-<version>-macos-arm64.dmg` | 双击打开，将 `Tiny Player.app` 拖到 `Applications` 快捷方式上，复制完成后推出镜像。 |
| `tiny-player-<version>-macos-arm64.zip` | 解压并将整个 `Tiny Player.app` 移至“应用程序”。 |

最低系统版本为 macOS 13.0。脚本按本机架构构建，本地仅验证了 Apple Silicon，CI 仅发布 arm64。

应用标识为 `dev.tiny-player.TinyPlayer`。Info.plist 使用三段数字版本，保留带预发布后缀的 `TinyPlayerVersion`，构建号取 `GITHUB_RUN_NUMBER`，本机默认为 1。已有的用户配置与缓存路径不变。

### 独立的 FFmpeg

[构建脚本](../packaging/macos/build-ffmpeg.sh)下载 [FFmpeg 9.1 源码](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz)，核对脚本中固定的 SHA-256，再构建动态库。禁用自动探测、Vulkan、命令行程序、编码器和封装器。配置检查覆盖 H.264 与 HEVC VideoToolbox 硬解、HTTPS 和音频变速。该版本单独固定，与 Linux 和 Windows 的动态版本解析独立。

下载缓存位于 `target/ffmpeg-9.1.tar.xz`，SDK 位于 `target/macos-ffmpeg`，Cargo 输出位于 `target/macos-cargo`。可用 `BUILD_JOBS` 控制 FFmpeg 的并发数。SDK 含安装目录的绝对路径，把仓库移到其他路径后，请先移走旧的 `target/macos-ffmpeg` 和 `target/macos-cargo` 再重建。首次下载和 Cargo 依赖准备完成后，可以设置 `CARGO_NET_OFFLINE=true` 离线打包。

要用相同的 SDK 跑测试，在同一 shell 中执行以下命令。硬件与真实窗口验证另见[视频输出与 HDR](gpui-video-macos.md#验证)。

```sh
bash packaging/macos/build-ffmpeg.sh
source packaging/macos/env.sh
cargo check --workspace --locked --all-targets
cargo test --workspace --locked
cargo clippy --workspace --locked --all-targets -- -D warnings
python3 -B -m unittest discover -s packaging/macos -p 'test_*.py' -v
```

### 应用包检查

[组装脚本](../packaging/macos/bundle.py)从主程序递归收集动态库，只接受系统路径和本项目 SDK 的六个 FFmpeg 库。主程序经 `@executable_path/../Frameworks` 加载库，库之间使用 `@loader_path`。检查包括库清单、架构、安装名、最低系统版本、RPATH 和签名。遇到意外的 Homebrew 或 Vulkan 链接时任务失败。

`Contents/Resources` 包含资源文件、图标、构建信息与许可材料。脚本先签动态库，再签应用。ZIP 会解压到带空格和中文的目录。DMG 使用系统自带的 `hdiutil` 创建只读压缩镜像，无需打开 Finder。脚本验证镜像签名与校验和，只读挂载并检查 `Applications` 是否指向 `/Applications`，将应用复制到临时目录后卸载镜像。

脚本对两份安装副本分别检查依赖与签名，并使用最小环境运行 `--check-bundle` 验证图标、播放资源与 FFmpeg 初始化。检查不会打开窗口、读取用户账号或改动 `/Applications` 下的现有应用。

```sh
codesign --verify --strict --deep --verbose=2 "/Applications/Tiny Player.app"
"/Applications/Tiny Player.app/Contents/MacOS/tiny-player" --check-bundle
```

## 自定义 Emby 客户端名称

按 ⌘Q 完全退出应用，打开 `/Applications/Tiny Player.app/Contents/Info.plist`，修改顶层字典中已有的 `client-name` 字符串。

```xml
<key>client-name</key>
<string>My Player</string>
```

修改 `Info.plist` 会使原签名失效。对自己构建的本地测试副本，可以在终端中完成修改和重新签名。如果应用安装在其他目录，请相应调整 `app` 的值。

```sh
app="/Applications/Tiny Player.app"
plutil -replace client-name -string "My Player" "$app/Contents/Info.plist"
codesign --force --sign - "$app"
codesign --verify --strict --deep "$app"
```

重新双击图标后，Emby 请求中的客户端名称和 `User-Agent` 都会使用新值。有效的 `--client-name` 参数可覆盖本次启动的名称。应用会去掉名称首尾的空白，忽略非字符串、空值或包含控制字符、双引号、反斜杠、英文逗号的名称。两处均无有效名称时使用 `Tiny Player`。

准备分发的应用应在签名和公证前设置好名称。

## Developer ID 签名和 Apple 公证

默认使用 ad-hoc 临时签名，适合本地验证。下载后的临时签名包可能被 Gatekeeper 阻止。正式分发前请准备 Developer ID Application 证书、包含 `notarytool` 和 `stapler` 的 Xcode 工具以及预先保存在钥匙串的公证凭据。

- `TINY_MACOS_SIGN_IDENTITY` 指定 Developer ID Application 签名身份。应用和动态库启用 hardened runtime。DMG 使用独立标识 `dev.tiny-player.TinyPlayer.dmg` 签名。两者都带有安全时间戳。
- `TINY_MACOS_NOTARY_PROFILE` 指定钥匙串里的 `notarytool` 配置。脚本先通过临时 ZIP 提交应用公证，装订并验证应用票据后生成分发用 ZIP 和 DMG，再单独提交已签名的 DMG 公证并装订镜像票据。两者都通过 Gatekeeper 检查后才输出最终安装包及校验文件。详见 [Apple 的 macOS 软件分发指南](https://developer.apple.com/documentation/xcode/packaging-mac-software-for-distribution)。
- `TINY_MACOS_KEYCHAIN` 可选，指定包含上述身份和配置的钥匙串。

已准备好凭据且要提交公证时运行以下命令。

```sh
TINY_MACOS_SIGN_IDENTITY='Developer ID Application: Your Name (TEAMID)' \
TINY_MACOS_NOTARY_PROFILE='tiny-player' \
bash scripts/package-macos.sh
```

## CI 与发布

`dev` 推送、PR 和手动运行会在 [GitHub 托管的 macOS 15 arm64 运行器](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)上构建和验证临时签名包，将 DMG、ZIP 及各自的 SHA-256 文件一并上传到 `release-macos`。有 Xcode Metal 工具链时，CI 还会离线编译应用内嵌的着色器。普通 CI 不运行依赖物理 GPU、图形会话和音频设备的忽略用例。合并重要渲染改动前可在本机运行上方链接里的硬件与窗口测试。

[发布工作流](../.github/workflows/release.yml)复用该任务。仅在 `master` 的发布步骤向[签名脚本](../packaging/macos/sign-ci.sh)提供以下 GitHub Actions Secrets。请勿将证书或密钥文件提交至仓库。

| Secret | 内容 |
| --- | --- |
| `MACOS_CERTIFICATE_P12_BASE64` | 包含 Developer ID 证书及私钥的 PKCS#12 文件的 Base64 |
| `MACOS_CERTIFICATE_PASSWORD` | 该文件的密码 |
| `MACOS_SIGN_IDENTITY` | Developer ID Application 签名身份 |
| `MACOS_NOTARY_KEY_BASE64` | App Store Connect 团队 API 私钥文件的 Base64 |
| `MACOS_NOTARY_KEY_ID` | 密钥 ID |
| `MACOS_NOTARY_ISSUER` | 签发者 ID |

全未设置时保留临时签名，并在发布说明中标明。部分设置、签名失败、公证未通过或验证失败均会阻止该次发布。凭据完整时，任务创建临时钥匙串，重新组装应用并签名、公证，结束时清理临时目录和钥匙串。最终发布任务要求 Linux、Windows 和 macOS 全部成功，校验各包 SHA-256 后沿用原有的标签和 GitHub Release 流程。
