# macOS 视频输出与 HDR

macOS 通过 FFmpeg 解码、CoreVideo 管理帧、GPUI Metal 绘制。Apple Silicon 的应用包内含 FFmpeg，不需要 Vulkan、libplacebo 或 Homebrew。构建发布包见 [macOS 打包与发布](macos-packaging.md)。

## 从源码运行

需要 Rust 1.100 或更新版本、Xcode Command Line Tools、pkg-config、FFmpeg 8.1 或 9.x。
FFmpeg 需要 avformat、avcodec、avutil、avfilter、swscale 和 swresample，硬解还需要 VideoToolbox。如果有多套 FFmpeg，请让 `FFMPEG_DIR` 与 `PKG_CONFIG_PATH` 指向同一套安装。

```sh
brew install pkgconf ffmpeg
pkg-config --modversion libavutil
ffmpeg -hide_banner -hwaccels
cargo check --workspace --locked
cargo run --locked --bin tiny-player
```

[引擎构建脚本](../crates/tiny-playback/build.rs)生成 FFmpeg HDR 和 Dolby Vision 元数据绑定，编译 [CoreVideo 桥接代码](../crates/tiny-playback/src/core_video.m)，跳过 libplacebo 和 Vulkan/DRM 绑定。GPUI 的 `runtime_shaders` 在运行时编译 Metal 着色器。着色器常量的 C 布局由 cbindgen 从 [tiny-video-color](../crates/video-color/src/lib.rs) 生成。

## 播放路径

| `TINY_HWDEC` | 解码与窗口呈现 |
| --- | --- |
| `auto` 或默认设置 | 优先 VideoToolbox，设备、协商或呈现线程报错后尝试软件解码 |
| `off` | 软解 SDR 经 swscale 输出 BGRA。软解 HDR 写入池化 P010 缓冲，再由 Metal 转换 |
| `videotoolbox` | 强制 VideoToolbox，优先从解码器的 IOSurface 直接创建 Metal 纹理 |

用户设置和开发设置使用相同的三个选项。自动模式下，VideoToolbox 失败后切换到软件解码，跳转时沿用已选的解码器。强制模式失败时直接报错。设置见[硬件解码](settings.md#硬件解码)。

- [呈现线程](../crates/tiny-playback/src/video_presenter/macos.rs)保留解码器的双平面 `420v`、`420f`、`x420` 或 `xf20`。原生路径跳过 VTPixelTransferSession，窗口缩放不生成另一张全帧视频表面。SDR 不满足条件时可转为 BT.601 全幅 `420f`。用 `TINY_METAL_NATIVE=0` 可对照该兼容路径，HDR 仍走高位深路径。
- 如果 HDR 帧在提交前发现缺少 IOSurface 等直接采样条件，呈现线程按原位深下载 YUV 帧，复用软解的 P010 上传路径，保留逐帧色彩和 Dolby Vision 元数据。窗口的色调映射始终由 Metal 执行。上传失败会报告渲染错误，避免在 CPU 上逐像素转换整帧 HDR。
- [GPUI Apple 渲染器](../vendor/gpui_platform_apple/src/metal_renderer.rs)按实际平面尺寸创建 R8/RG8 或 R16/RG16 纹理。Metal 命令完成回调持有像素缓冲和两张 CVMetalTexture，防止解码器过早复用。解码、准备与调度仍按 8 帧的输入表面预算控制送包。字幕和控件独立绘制。
- 应用窗口选择 `VideoDestination::core_video()`。默认的 headless 目的地约定输出 BGRA，硬解时需要回传，HDR 会映射到 SDR。播放信息里的 **Video Path** 显示本次输入与输出，**Video Signal** 给出信号和累计原生帧数，**VT Copyback** 统计显式下载的帧数与 YUV 字节数。

## 色彩处理

[逐帧色彩解析](../crates/tiny-playback/src/backend/ffmpeg/video/apple_color.rs)在可能丢弃迟到帧之前运行。色彩参数通过场景传给 [Metal 片段着色器](../vendor/gpui_platform_apple/src/shaders.metal)。色彩矩阵、色度位置和可见尺寸来自解码帧，量化范围和位深由实际 CoreVideo 格式决定。参考了 [Plays 的 HDR 处理](https://github.com/velocityzen/Plays/tree/53d9fc03893450581636c7f1838af57b135fb8bf/crates/hdr) 与其 GPUI 渲染器，许可见 [MIT](../vendor/LICENSE-Plays-MIT)。

| 信号 | 实现与限制 |
| --- | --- |
| SDR | 支持全幅和限幅，按帧使用 BT.601、BT.709 或 BT.2020 等矩阵。无标记的高清视频默认 BT.709，标清默认 BT.601 |
| HDR10 | ST 2084 PQ 转线性亮度，优先用 MaxCLL，其次为母版显示峰值，缺失时默认 1000 尼特 |
| HLG | 使用 BT.2100 逆 OETF 和参考 1000 尼特、系统伽马 1.2 的 OOTF |
| Dolby Vision Profile 5 | 从 FFmpeg 帧元数据或 HEVC RPU 读取分段多项式、最高三阶 MMR、IPT 到 LMS 和 LMS 到 BT.2020 的变换。按 Level 1 和母版峰值调整映射。无法解析有效变换时报告错误 |
| Dolby Vision Profile 7/8 | 显示兼容基础层。PQ 基础层可使用 RPU 亮度信息，HLG 按 HLG 显示。未合成增强层或实现全部 Dolby Vision 显示管理参数 |

窗口使用 RGBA16Float 和扩展 sRGB。HDR 出现在场景中时开启 EDR，每次绘制从所在窗口的 NSScreen 读取当前可用亮度余量。BT.2020 或 Display P3 转到图层色域后，以 203 尼特为参考白点，按最大通道统一压缩高光。余量为 1 或无法读取时输出 SDR。离开 HDR 画面后关闭 EDR。移动到其他屏幕或调整系统亮度后，在下一次绘制时更新。

## 验证

```sh
cargo test --workspace --locked
cargo test --workspace --locked videotoolbox -- --include-ignored --nocapture
cargo test --locked --test macos_video -- --include-ignored --nocapture --test-threads=1
TINY_HWDEC=off cargo run --locked --example local_macos_smoke
TINY_HWDEC=videotoolbox cargo run --locked --example local_macos_smoke
TINY_SMOKE_HDR=1 TINY_HWDEC=off cargo run --locked --example local_macos_smoke
TINY_SMOKE_HDR=1 TINY_HWDEC=videotoolbox cargo run --locked --example local_macos_smoke
```

硬件测试需要 VideoToolbox、IOSurface、Metal、CoreAudio 和带 libx264、libx265 的 `ffmpeg` 命令行工具。窗口示例通过本机 HTTP Range 服务提供 HEVC、AAC、FLAC、SRT 与 PGS，核对信号和两帧不同的彩色画面后自动退出，无需 Emby 账号。只在测试中回读 Metal 图像进行像素检查。

在 M1、macOS 27.3、Rust 1.100.1 和发布用 FFmpeg 9.1 上运行了[集成测试](../tests/macos_video.rs)，包括切源、暂停跳转、倍速、音轨和字幕切换。[引擎硬解用例](../crates/tiny-playback/src/backend/ffmpeg/tests/videotoolbox.rs)还覆盖原生直采、模拟缺少 IOSurface 时的 P010 上传、无窗口 BGRA 输出、自动回退及强制模式报错。

| 本机样片或测试 | 实测结果 |
| --- | --- |
| HEVC BT.709 限幅、BT.601 全幅及 10 位 BT.709 限幅 | Metal 和软件参考在 7 个色条内部各通道相差不超过 8/255 |
| HEVC Main 10 PQ、HLG 和带逐帧 RPU 的 Profile 5 | 软解上传与硬解直采的 SDR 输出均与 CPU 参考相差小于 0.025。模拟 4 倍 EDR 余量后高光分量分别约为 1.824、1.714、1.824，暗部不变。另用非恒等三阶 MMR 对照 CPU 与 GPU |
| HEVC Main 10，3840 × 2160，24 fps，8 秒，PQ、HLG 和 Profile 5 各一段 | 在 GPUI 播放窗口分别测试自动模式、模拟缺少 IOSurface 和软件解码。9 组各绘制 192 张新画面，输出队列均未丢帧。自动模式均为原生直采。模拟缺少 IOSurface 时逐帧下载并上传 P010，呈现线程耗时中位数分别为 4.84、5.04 和 4.68 ms |
| H.264 3840 × 2160，60 fps，2 秒单色画面和静音 AAC，离屏输出 1920 × 1080 | 两条路径均有 120 个 Metal 命令缓冲完成，回传均为 0 字节。单次独立运行中，原生路径的呈现线程均值 0.026 ms，GPU 均值 1.723 ms。像素传输路径分别为 5.828 ms、1.973 ms |

这些数据来自合成短片。窗口测试统计播放页面绘制的新画面，呈现线程耗时不含 GPU 执行和屏幕合成。实际屏幕刷新率及 EDR 峰值仍需在目标显示器上测量。真实 Emby 服务、长时间播放和 Intel Mac 尚未实测。VideoToolbox 日志能确认系统解码接口，具体硬件单元使用情况需单独分析。GPUI 提交后产生的异步 GPU 错误无法同步反馈给解码器。

---

## 早期方案与原型记录

以下记录对应 tiny-player `28a8bc9` 与 [Plays `53d9fc03`](https://github.com/velocityzen/Plays/tree/53d9fc03893450581636c7f1838af57b135fb8bf) 的实现前对照。原型使用 FFmpeg 7.1。历史构建限制和候选方案仅供参考，当前运行步骤见上文。另见 [Plays 的 Linux 输出对照](gpui-video-plays.md)。

## 原型验证

环境为 Apple M1、macOS 27.3、Rust 1.100.1、Homebrew FFmpeg 7.1。用临时独立程序连接 FFmpeg、CoreVideo、VideoToolbox（下文简称 VT）和 Metal，加载本项目的 `vendor/gpui` 与锁定版本 `gpui_platform_apple 0.3.0`，启用 `runtime_shaders` 和 `test-support`。没有启动 Plays 或 tiny-player 的窗口。

每段取前三帧，解码器的 `get_format` 只接受 `AV_PIX_FMT_VIDEOTOOLBOX`。检查 `hw_frames_ctx` 和 `data[3]`，持有像素缓冲的独立引用，释放解码帧后再创建 Metal 平面纹理。用 `PaintSurface` 和 `MetalRenderer::render_scene_to_image` 分别测试原帧和转换帧。结果列中的次数按每种输入独立统计。

| 输入 | 实际解码缓冲及可创建的 Metal 纹理 | GPUI 直接画原帧 | 转为 160 × 90 的 `420f` 后绘制 |
| --- | --- | --- | --- |
| [H.264 Main](../crates/tiny-playback/src/backend/ffmpeg/codec/tests/data/vaapi_h264.mkv)，320 × 180 | `420v`，NV12，R8 / RG8 | 0/3 | 3/3 |
| [HEVC Main 10](../crates/tiny-playback/src/backend/ffmpeg/codec/tests/data/vaapi_hevc10.mkv)，BT.2020 PQ | `x420`，P010，R16 / RG16 | 0/3 | 跳过，需 HDR 色调映射 |
| [H.264 High 10](../crates/tiny-playback/src/backend/ffmpeg/codec/tests/data/auto_h264_high10.mkv)，无 HDR 标记 | `x420`，P010，R16 / RG16 | 0/3 | 3/3 |
| 临时生成的 H.264 BT.709 限幅色条，1280 × 720 | `420v`，NV12，R8 / RG8 | 0/3 | 3/3 |

所有原帧均有 IOSurface，两平面都能创建 Metal 纹理。GPUI 对 `420v` 和 `x420` 均返回 `unsupported surface pixel format`。[GPUI 的 Apple 渲染器](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_apple/src/metal_renderer.rs#L1214-L1258)只接受全幅 8 位双平面 `420f`，[着色器](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_apple/src/shaders.metal#L953-L969)使用固定的 BT.601 系数。

色条经像素传输并指定目标矩阵 BT.601 后可显示。用 FFmpeg 的 `scale=160:90:in_color_matrix=bt709:in_range=tv,format=rgba` 作为参照，在第一帧的第 20 行按横坐标 20、40、60、80、100、120、140 采样（从 0 计）。前 6 点的 RGB 单通道最大偏差不超过 5/255，最后一个色条边界点的蓝通道相差 67/255。缩放滤镜和色度位置尚未对齐，仍需同尺寸色块及边缘对照。

这次读取离屏结果仅用于检查像素。尚未测量窗口合成、4K 性能、功耗或音画同步。拿到 VT 帧只能确认解码接口和缓冲路径。[FFmpeg 8.1 的会话配置](https://github.com/FFmpeg/FFmpeg/blob/n8.1/libavcodec/videotoolbox.c#L780-L787)对 HEVC 使用允许硬件加速的选项。若要确认实际硬件单元，能访问会话时查询 [Apple 的硬解状态属性](https://developer.apple.com/documentation/videotoolbox/kvtdecompressionpropertykey_usinghardwareacceleratedvideodecoder)，否则在目标机单独做性能分析。High 10 在本机能输出 VT 帧，不能把它当成一定触发软解回退的反例。

可在仓库根目录复核 FFmpeg 输出。查看输出流是否为 `videotoolbox_vld`，并检查日志中的初始化和重新协商。沙箱内曾因 IOSurface 初始化失败而悄悄退回 `yuv420p`，进程仍成功退出。下面的命令只检查解码，不覆盖上表的纹理和绘制测试。

```sh
samples=crates/tiny-playback/src/backend/ffmpeg/codec/tests/data
for name in vaapi_h264 vaapi_hevc10 auto_h264_high10; do
  ffmpeg -hide_banner -loglevel debug -hwaccel videotoolbox \
    -hwaccel_output_format videotoolbox_vld -i "$samples/$name.mkv" \
    -map 0:v:0 -an -frames:v 3 -f null -
done
```

## 从 Plays 复用哪些设计

| 环节 | Plays 的做法 | tiny-player 的取舍 |
| --- | --- | --- |
| 解码 | [设备选择](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/crates/decoders/src/lib.rs#L128-L198)枚举 FFmpeg 配置，挂接 `hw_device_ctx`，按实际帧判断硬解。[macOS 策略](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/crates/decoders/src/lib+macos.rs)对 AV1 预查能力，硬解按单线程处理 | 沿用现有严格协商和候选回退，VT 从单解码线程起测。保留按 codec ID 查替代解码器的逻辑 |
| SDR | [Converter](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/src/media/videotoolbox.rs#L630-L685)使用 `VTPixelTransferSession` 做矩阵、范围转换及缩放，目标由 `CVPixelBufferPool` 提供 | 第一版可直接接现有 [Window::paint_surface](../vendor/gpui/src/window.rs#L6069-L6088)，避免应用显式整帧下载及 BGRA 再上传。[像素传输](https://developer.apple.com/documentation/videotoolbox/vtpixeltransfersessiontransferimage%28_%3Afrom%3Ato%3A%29)仍写入新缓冲，不能称为原帧直通 |
| HDR | 只有 HDR 且[尺寸、格式、IOSurface 和 BT.2020 矩阵匹配](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/src/media/videotoolbox.rs#L981-L1000)才复用原缓冲。其余走转换或回传 | 10 位也可能是 SDR。先保留原始色彩信息，分别处理 PQ、HLG 和 Dolby Vision |
| 窗口呈现 | [定制 GPUI 0.2.2](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/vendor/gpui/PLAYS.md) 增加了 HDR 着色器、半浮点输出和 EDR。[独立视频层](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/vendor/gpui/src/platform/mac/video_layers.rs#L1-L8)还可按显示刷新在主线程外绘制 | tiny-player 使用拆分后的 GPUI 0.3。先复用页面按需唤醒和字幕叠加。只有主线程实测影响帧间隔时，再考虑独立图层和第二套呈现调度 |

## 原有的构建和软件回退问题

本机执行 `cargo check --workspace --locked --offline` 在 [tiny-playback/build.rs](../crates/tiny-playback/build.rs#L30-L93) 探测 `libplacebo` 7.x 时失败。另有两项独立限制。

* 本机 `pkg-config` 返回的 `libavutil` 为 `59.39.100`，低于项目的 `>= 60.26.100, < 62`。建议使用启用 VideoToolbox 的 FFmpeg 8.1 或 9.x，确保 `FFMPEG_DIR` 与 `PKG_CONFIG_PATH` 指向同一套库和头文件。[Plays 构建脚本](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/script/build-ffmpeg#L166-L186)禁用了 avfilter，而本项目的[音频变速](../crates/tiny-playback/src/backend/ffmpeg/codec/audio_tempo.rs#L191-L225)需要 `abuffer`、`atempo` 和 `abuffersink`。保留 avformat、avcodec、avutil、avfilter、swscale 和 swresample。
* 单独检查 `gpui_platform_apple` 时，当前 Command Line Tools 的 `xcrun` 找不到 `metal`。加 `--features gpui_platform/runtime_shaders` 后 Apple 平台依赖通过检查，工作空间仍受引擎构建阻塞。开发可用这个 feature，预编译着色器时用带 Metal 编译工具的 Xcode 工具链。

按目标平台拆分构建。macOS 保留 libavutil 版本检查，将 `dovi_meta.h` 的绑定独立生成，[ffmpeg_dovi.rs](../crates/tiny-playback/src/ffmpeg_dovi.rs#L5) 目前从 `ffmpeg_vulkan` 导入这些类型。将 libplacebo、Vulkan/DRM 绑定、依赖它们的实现及测试限定到相应平台。构建脚本用 `CARGO_CFG_TARGET_OS` 判断目标。仅跳过库探测会留下 [lib.rs](../crates/tiny-playback/src/lib.rs#L25-L35)、[hw.rs](../crates/tiny-playback/src/backend/ffmpeg/hw.rs#L1-L18) 和 presenter 的引用。

**仅设置 `TINY_HWDEC=off` 仍走 Vulkan。** [帧转换](../crates/tiny-playback/src/backend/ffmpeg/video.rs#L178-L216)优先把常见 YUV 保留为 `RawVideo`，[BGRA 输出](../crates/tiny-playback/src/video_presenter.rs#L964-L1003)仍会创建 `LibplaceboToneMapper`。第一步应让 macOS 软件 SDR 帧走独立的 swscale → BGRA 路径，显式处理矩阵与范围，尺寸或格式变化时重建 [VideoScaler](../crates/tiny-playback/src/backend/ffmpeg/codec/video_scaler.rs#L4-L60)。保留 `VideoDestination::default()` 和 [headless 示例](../crates/tiny-playback/examples/headless.rs)的 BGRA 契约。HDR 需要另行处理，普通 YUV 转 RGB 无法完成色调映射。

## 原始接入方案

```text
Emby 直链 → 现有 AVIO / demux 缓存 → FFmpeg 解码
  ├─ VT 帧 → 保留 AVFrame 引用 → 按时钟选帧 → 渲染线程转 420f → paint_surface
  └─ 软件 SDR 帧或显式回传 → swscale 转 BGRA → 按时钟选帧 → paint_image

两条路径共用 GPUI 视频视口、字幕、控件和状态提示
```

### 1. 解码候选和错误恢复

* 在 [hardware_decode.rs](../crates/tiny-playback/src/hardware_decode.rs) 增加 `VideoToolbox` 后端和 `ForceVideoToolbox` 模式，建议对应 `TINY_HWDEC=videotoolbox`。macOS 的自动模式按 VideoToolbox → 软件解码的顺序尝试。强制模式协商失败要报错。旧配置里的 Vulkan / VA-API 要提示平台不支持，保留原值。
* 同时改 [AutoDecodePlan](../crates/tiny-playback/src/backend/ffmpeg/hw/auto.rs#L70-L80) 和 [Decoder::open_video](../crates/tiny-playback/src/backend/ffmpeg/codec/decoder_open.rs#L21-L41)。目前非 Linux 会创建 Vulkan 设备，前置检查也仅识别 Vulkan 和 Linux VA-API，单改候选顺序会被提前送入软件解码。
* 复用 [supports_hw_config](../crates/tiny-playback/src/backend/ffmpeg/hw.rs#L316-L378)，匹配 `AV_HWDEVICE_TYPE_VIDEOTOOLBOX`、`AV_PIX_FMT_VIDEOTOOLBOX` 及 `HW_DEVICE_CTX`。用 `av_hwdevice_ctx_create` 创建设备，给解码器独立引用，保留 [get_format](../crates/tiny-playback/src/backend/ffmpeg/codec.rs#L485-L515) 和[逐帧校验](../crates/tiny-playback/src/backend/ffmpeg/codec/decoder_runtime.rs#L161-L258)。VT 单独配置，跳过 [Vulkan 的额外帧数及 UNSAFE_OUTPUT 标志](../crates/tiny-playback/src/backend/ffmpeg/hw.rs#L228-L265)。
* [运行时回退](../crates/tiny-playback/src/backend/ffmpeg/playback_loop/video/video_decode_pipeline/queue.rs#L52-L65)依赖错误文本。改为按设备、格式协商、像素传输和渲染错误分类，复用[候选消耗与重新定位](../crates/tiny-playback/src/backend/ffmpeg/playback_loop/run/auto_decode.rs#L41-L96)。普通坏包、用户取消和队列已满不切换后端。显式回传用 `av_hwframe_transfer_data` 保留 NV12/P010，再用 `av_frame_copy_props` 复制属性。
* [HEVC 同后端重开](../crates/tiny-playback/src/backend/ffmpeg/playback_loop/video/video_decode_pipeline/same_hardware.rs#L290-L327)对无 Vulkan 设备的情况仅放行 `ForceVaapi`。按后端能力决定是否预热，让 VT 重开后直接重放。[Plays 在 seek 后检查参考帧](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/crates/decoders/src/decoder.rs#L168-L182)，对可能沿用旧参考的输入重建解码器。tiny-player 可用已有的安全随机访问点和代次机制验证开放 GOP、HEVC CRA、反向跳转，必要时重开 VT 会话。

### 2. 引擎输出与线程安全

* 在 [FramePixels](../crates/tiny-playback/src/render_host/frame.rs#L36-L47) 增加 macOS 专用变体。在 `VideoFrameConverter` 进入软件分支前识别 VT 帧，复用 [FfmpegFrameRef](../crates/tiny-playback/src/render_host/vulkan.rs#L119-L176) 持有解码帧。建议把 FFmpeg 引用封装从 Vulkan 模块移出。通过 [FFmpeg 的帧字段](https://ffmpeg.org/doxygen/8.1/videotoolbox_8c_source.html#l00138) `data[3]` 借用像素缓冲，若要独立于 AVFrame 保存，须先增加引用计数。
* 让 [VideoDestination 和 PresentedFrame](../crates/tiny-playback/src/video_presenter.rs#L114-L177) 支持 `CoreVideo`。把目的地传到 `VideoRenderRequest`，目前 macOS [会丢弃该参数](../crates/tiny-playback/src/video_presenter.rs#L241-L247)。隔离 [Completion](../crates/tiny-playback/src/video_presenter/completion.rs#L32-L73) 与 libplacebo 的计时、预热和回退状态。保留队列、过期帧丢弃、会话代次、PTS 和唤醒，转换放在选帧之后的渲染线程，避免为跳过的帧转换像素。
* SDR 复用传输会话，按实际输出尺寸和格式重建缓冲池，要求 IOSurface 和 Metal 兼容。保留源矩阵、范围、原色、传递函数和色度位置。遇到无标记片源时采用明确的推断规则并记录。仅当源已满足 `420f`、矩阵、尺寸和纹理条件时考虑直接复用。
* 本地 Rust 编译验证了 `Window::paint_surface` 的参数类型。当前 `objc2-core-video 0.3.2` 的 `CFRetained<CVPixelBuffer>` 无法满足工作线程通道所需的 `Send`。用私有、只读且独占交付的帧封装，完成所有像素和附件写入后再移交，UI 线程才取得 GPUI 需要的强引用。限定并审查跨线程安全条件，避免给任意可变缓冲声明 `Send + Sync`。引擎不依赖 GPUI，不向应用暴露 FFmpeg 指针。
* 分开计算解码表面和转换目标的存活数。按未对齐的 3840 × 2160 P010 估算，单帧约 23.7 MiB，[现有 48 帧上限](../crates/tiny-playback/src/backend/ffmpeg/constants.rs#L22-L28)若全占满约 1.11 GiB，另有解码器参考帧和输出。验证[送包背压](../crates/tiny-playback/src/backend/ffmpeg/video.rs#L70-L76)与[再缓冲恢复条件](../crates/tiny-playback/src/backend/ffmpeg/playback_loop/output/output_rebuffer.rs#L475-L492)能同时满足，避免帧池已满还在等待更多帧。锁外释放旧引用。

### 3. GPUI 页面和诊断

[页面适配器](../src/player/image_resources.rs#L16-L42)目前把所有结果转为 `Arc<RenderImage>`。把[当前帧](../src/player/page/presentation.rs#L86-L95)改成图像或 CoreVideo 帧的枚举，[VideoFrameElement](../src/player/page/video_element.rs#L50-L74)按同一组 `aspect_fit_bounds` 分派 `paint_image` 或 `paint_surface`。复用[物理像素视口](../src/player/page/render.rs#L103-L116)和[独立字幕层](../src/player/page/view.rs#L88-L98)。只有图集图像需要原有的延迟驱逐。

给每次发布分配独立内容 ID，更新 `current_id` 和 [Redraws / pump_video](../src/player/page/video_updates.rs#L112-L126)。复用缓冲地址或重复 PTS 仍要触发新帧重绘，暂停时保留同一帧。GPUI 已在 [Metal 完成回调](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_apple/src/metal_renderer.rs#L542-L560)保留纹理包装，后续扩展须继续遵守 [CoreVideo 纹理的生命周期](https://developer.apple.com/documentation/corevideo/cvmetaltexturecachecreatetexturefromimage%28_%3A_%3A_%3A_%3A_%3A_%3A_%3A_%3A_%3A%29)。`paint_surface` 仅登记绘制，不同步返回导入错误。提交前检查格式、尺寸和 IOSurface，若要求绘制失败后自动恢复暂停首帧，需补渲染器错误通知和同帧重试。

[设置](../src/settings/view/controls.rs#L191-L226)按平台显示候选。[播放信息](../src/player/page/controls/stats.rs#L216-L267)目前固定显示 `vulkan`，非 Windows 统计 DMA-BUF。改为分别报告实际解码后端、输入格式、传输次数、输出路径、CPU 回传字节及失败原因。区分 `VT 420v → 420f → Metal`、`VT → CPU BGRA` 和 `软件 → CPU BGRA`，单列页面新增帧与丢帧。

## 如果首版必须支持 HDR

**应提前扩展 Metal 渲染器。** [当前 GPUI 补丁](../vendor/README.md)只包含核心、wgpu 和 D3D11，实际的 Apple 渲染器来自 [gpui_platform_apple](../Cargo.lock#L2340)。按 0.3.0 引入该 crate 的本地补丁，扩展 `draw_surfaces`、`shaders.metal` 和相应离屏测试。改动场景参数时同步检查着色器头文件的生成来源。可将直接采样和色彩处理分两步交付。

1. 支持 `420v` / `420f` 的 R8、RG8 和 `x420` / `xf20` 的 R16、RG16 纹理，按每帧范围、矩阵、位深和色度位置转换。适配时优先复用原缓冲，纹理不能导入时才用像素传输。先在 BGRA8 窗口把 HDR 映射到 SDR。[现有分类](../crates/tiny-playback/src/backend/ffmpeg/video.rs#L400-L426)将 PQ 和 HLG 合并为 `Hdr10Bt2020`，[libplacebo 映射](../crates/tiny-playback/src/libplacebo/color.rs#L39-L50)统一按 PQ 处理。新路径需要保留两者差异，并把源色域映射到实际窗口色域。
2. 原生 HDR 另测 [EDR 图层和色彩空间](https://developer.apple.com/documentation/metal/using-color-spaces-to-display-hdr-content)，可参考 Plays 的 RGBA16Float、扩展 sRGB 和逐屏亮度余量。跨屏移动时检查 SDR 白点、字幕和控件亮度。Dolby Vision Profile 5 必须实现重塑及元数据校验，普通 PQ 映射不能替代。未支持的内容提示选择兼容片源。

如果首发要求复用现有 libplacebo 色调映射，可并行验证 VT 回传 → CPU YUV → libplacebo / MoltenVK → CPU BGRA → GPUI。该路线还要验证 Vulkan 初始化、额外传输、依赖打包和功耗，现有 DMA-BUF / D3D11 输出均无法直接复用。本次未验证该路线。仅为 SDR 播放引入它的收益有限。

## 交付顺序和验收

| 阶段 | 建议验收条件 | 主要风险 |
| --- | --- | --- |
| 1. arm64 构建和软解 | 无 Vulkan SDK、libplacebo 的环境通过 `cargo check --workspace --locked`，`TINY_HWDEC=off` 下 headless 消费普通 YUV 样片并到达结尾，窗口可播 Emby SDR 直链 | 原生依赖、平台条件、颜色范围 |
| 2. VT + GPUI SDR | H.264、HEVC SDR 播放，正常路径无显式整帧回传。注入设备、协商和转换失败，验证 Auto 只消耗一次失败候选，强制模式明确报错。暂停首帧、切集、反复 seek、倍速、切音轨及 PGS / 文本字幕通过 | 生命周期、重开、背压及音画同步 |
| 3. 直接采样与 HDR | 以同片源、同视口比较 CPU、像素传输和直接采样。分别验收 BT.601 / BT.709、全幅 / 限幅、10 位 SDR、PQ、HLG、EDR 及 Profile 5，覆盖内外屏 | 颜色、GPU 完成时机、维护 Apple 渲染补丁 |
| 4. 发布 | 在没有 Homebrew 的干净机器上运行可移动的 `.app`，核对资源、动态库、签名和公证。增加 macOS CI，保留 Linux / Windows 回归 | 依赖打包与真机覆盖 |

阶段 2 建议加入 1080p 和 4K 24/60 fps 长片，对比首帧、帧间隔 P95、丢帧、音画偏移、存活表面峰值、CPU 占用与功耗。反复切换窗口大小、全屏和关闭播放器后，确认内存回落、旧代次帧不再出现。仅用 headless 示例会绕开 GPUI，GPU 绘制和颜色需要额外的离屏测试与真机窗口测试。Intel Mac、AV1 和其他硬件组合应单独建立实测记录。

另有三项影响应用层的交付范围。

* **Emby**　[设备配置](../src/player/profile.rs#L206-L224)包含 `dvhe` 和 `dvh1`，而[取流逻辑](../src/player/adapter.rs#L45-L55)只选 `DirectStreamUrl`。按已验证的解码及色彩能力声明直放支持，并检查实际片源。若需要服务器转码回退，须另接转码地址和会话流程。
* **桌面体验**　[音频输出](../crates/tiny-playback/src/backend/ffmpeg/audio/output.rs#L28)已用 CPAL 默认宿主，可从 CoreAudio 验证耳机切换、延迟和恢复。[窗口配置](../src/app/window.rs#L330-L354)与[标题栏](../src/ui/titlebar.rs#L86-L127)需避开 macOS 原生红黄绿按钮。验证 Retina 缩放、快捷键、全屏和[防休眠](../src/player/power.rs)。重点检查播放时屏幕是否仍会熄灭，暂停及关闭后是否释放抑制。
* **分发**　[资源查找](../src/assets.rs#L23-L41)目前查找 `share/tiny-player/assets` 或源码路径。加上 `Contents/Resources`，可参考 [Plays 打包流程](https://github.com/velocityzen/Plays/blob/53d9fc03893450581636c7f1838af57b135fb8bf/script/bundle-macos)。动态链接时把 FFmpeg 及其非系统依赖放入应用包，检查 `@rpath` 和 `otool -L`，避免运行时依赖开发机路径。
