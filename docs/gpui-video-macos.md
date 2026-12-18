# macOS SDR 播放

应用在 macOS 上通过 GPUI Metal 显示 SDR 视频。Linux 和 Windows 继续使用 Vulkan/libplacebo。
目前已在 Apple Silicon 的 M1 上完成源码构建、软件解码、VideoToolbox、离屏绘制和本地 HTTP 窗口验证。还没有可分发的 macOS 应用包。

## 构建与运行

需要 Rust 1.100 或更新版本、Xcode Command Line Tools、pkg-config、FFmpeg 8.1 或 9.x。
FFmpeg 需要 avformat、avcodec、avutil、avfilter、swscale、swresample。硬解还需启用 VideoToolbox。可用 Homebrew 安装 `pkgconf` 和 `ffmpeg`。
如果有多套 FFmpeg，请让 `FFMPEG_DIR` 与 `PKG_CONFIG_PATH` 指向同一套安装。

```sh
pkg-config --modversion libavutil
ffmpeg -hide_banner -hwaccels
cargo check --workspace --locked
cargo run --locked --bin tiny-player
```

[构建脚本](../crates/tiny-playback/build.rs)按目标平台选择依赖。macOS 单独生成 FFmpeg Dolby Vision 元数据绑定，编译 [CoreVideo 桥接代码](../crates/tiny-playback/src/core_video.m)，跳过 libplacebo 和 Vulkan/DRM 绑定。GPUI 启用 `font-kit` 和 `runtime_shaders`，无需单独安装 Metal 着色器编译工具。

## 播放路径

| `TINY_HWDEC` | 解码与窗口呈现 |
| --- | --- |
| `auto` 或默认设置 | 先尝试 VideoToolbox，设备、协商或渲染转换失败后使用软件解码 |
| `off` | FFmpeg 软件解码 → swscale → CPU BGRA → GPUI 图像 |
| `videotoolbox` | 强制 VideoToolbox → 像素传输 → CoreVideo 420f → GPUI Metal |
| `auto-copy` | 在普通 Auto 的两个候选之间加入显式 VideoToolbox 回传 |
| `videotoolbox-copy` | 强制 VideoToolbox → 下载 NV12/P010 → swscale → CPU BGRA |

自动模式按本次播放的候选列表恢复，跳转保留已消耗的候选，强制模式失败直接报错。设置说明见[硬件解码](settings.md#硬件解码)。

* [软件解码](../crates/tiny-playback/src/backend/ffmpeg/codec/video_scaler.rs)按帧配置色彩矩阵与范围，尺寸或像素格式变化时重建转换器。缺少矩阵标记时，对高度超过 576 或宽度超过 1024 的画面使用 BT.709，其余使用 BT.601。未标范围的普通 YUV 使用限幅，旧式 YUVJ 使用全幅。
* [硬件帧](../crates/tiny-playback/src/backend/ffmpeg/video.rs)持有 FFmpeg 的 AVFrame 引用。解码、准备、调度、呈现共享输入表面计数，持有 8 帧时暂停新送包，已提交的包仍可输出。再缓冲期间达到资源上限且有连续视频帧时，允许视频以现有窗口恢复，保留音频和网络预读检查。
* [呈现线程](../crates/tiny-playback/src/video_presenter/macos.rs)在选帧后用 VTPixelTransferSession 做矩阵转换、范围转换和缩放。按输出尺寸复用支持 IOSurface 和 Metal 的目标池。GPUI 0.3 的 `paint_surface` 接收全幅 BT.601 双平面 `420f`。像素传输会写入新缓冲，应用无需把整帧下载到 CPU 或上传 BGRA。字幕和控件继续使用原播放页的独立图层。
* 引擎默认的 `VideoDestination::default()` 和 headless 示例约定输出 BGRA。使用 VideoToolbox 时它们会回传。应用窗口主动选择 `VideoDestination::core_video()`。播放信息的 **Video Path** 展示最近的输入与输出，**VT Copyback** 单独累计显式下载的帧数与 YUV 净数据量，**Rendered** 中的 BGRA 字节数包含软件解码输出。

暂不支持 PQ、HLG 和 Dolby Vision Profile 5，遇到这些输入会提示选择 SDR 片源。10 位 SDR 可转换到 8 位输出。VideoToolbox 帧确认的是系统解码接口，实际硬件单元使用情况需单独测量。GPUI 录制绘制命令后发生的 Metal 驱动错误没有同步反馈给解码器。

## 复核

```sh
samples=crates/tiny-playback/src/backend/ffmpeg/codec/tests/data
TINY_HWDEC=off cargo run --locked -p tiny-playback --example headless -- "$samples/vaapi_h264.mkv"
unset TINY_HWDEC
cargo test --workspace --locked
cargo test --workspace --locked videotoolbox -- --include-ignored --nocapture
TINY_HWDEC=off cargo run --locked --example local_macos_smoke
TINY_HWDEC=videotoolbox cargo run --locked --example local_macos_smoke
```

硬件测试需要访问 VideoToolbox、IOSurface、Metal 和 CoreAudio，窗口示例还需要图形会话和本机回环端口。测试使用带 libx264 和 libx265 的 `ffmpeg` 生成临时素材。窗口示例在本地提供 HTTP Range 服务，显示两帧不同的测试画面后退出，无需 Emby 账号。仅测试代码读取绘制结果做像素检查。

在 M1、macOS 27.3、Rust 1.100.1、Homebrew FFmpeg 9.1（禁用 Vulkan）上，软件解码 H.264 样片输出 40 帧到片尾。[硬件用例](../tests/macos_video.rs)覆盖 H.264、HEVC、切换片源、暂停跳转、倍速、AAC 切换到 FLAC、SRT 切换到 PGS。引擎还测试了[转换失败回退和强制模式报错](../crates/tiny-playback/src/backend/ffmpeg/tests/videotoolbox.rs)。

| 本机样片 | 实测结果 |
| --- | --- |
| HEVC SDR，8 位 BT.709 限幅、8 位 BT.601 全幅、10 位 BT.709 限幅 | 分别收到 `420v`、`420f`、`x420`。在 7 个色条内部采样，离屏 Metal 结果与软件参考各通道差值均不超过 8/255 |
| H.264 3840 × 2160，60 fps，2 秒，单色画面和静音 AAC | 缩放到 1920 × 1080，呈现线程输出 120 帧 CoreVideo，显式回传 0 字节，片尾队列已清空 |

短片测试验证帧生命周期和队列排空，不代表窗口实际刷新率。真实 Emby 服务、长时间 4K 播放、Intel Mac 和发布打包仍需单独验证。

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

* 在 [hardware_decode.rs](../crates/tiny-playback/src/hardware_decode.rs) 增加 `VideoToolbox` 后端和 `ForceVideoToolbox` 模式，建议对应 `TINY_HWDEC=videotoolbox`。macOS 普通 Auto 顺序为 VideoToolbox → 软件。开发模式 `AutoWithCopyback` 可在两者间增加显式 VT 回传，方便区分解码和渲染故障。强制模式协商失败要报错。旧配置里的 Vulkan / VA-API 要提示平台不支持，保留原值。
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
