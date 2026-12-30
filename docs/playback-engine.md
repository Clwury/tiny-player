# 应用与播放引擎

应用依赖 `tiny-playback`。macOS 引擎和 GPUI 通过无窗口依赖的 `tiny-video-color` 共享帧色彩参数。
根目录保留应用包、资源与打包入口，各包共用根目录的 `Cargo.lock` 和 `target/`。

| 所属包 | 模块与职责 |
| --- | --- |
| `tiny-player` | 窗口、主题、主页、设置、Emby、播放页面、剧集队列、会话上报和偏好持久化 |
| `tiny-playback` | FFmpeg 解码、HTTP 与 demux 缓存、音频、时钟与调度、Vulkan/libplacebo 和 CoreVideo 输出 |
| `tiny-video-color` | 帧色彩参数、Dolby Vision 重塑、Metal 着色器常量布局和 CPU 参考实现 |

应用的 `src/player.rs` 保留页面接口，并转导出常用引擎类型。
`src/media/tracks.rs` 通过应用内扩展 trait 将 Emby 媒体流转换为引擎轨道；
语言选择、轨道偏好和 Emby device profile 留在应用包。

## 应用层起播计时

`playback launch timing` 使用进程内的 `launch` 编号和页面内的 `seek` 序号，`seek=0` 表示首次打开。详情页和队列分别从进入播放或切集处理函数开始计时。请求通过现有令牌检查之后才随页面传递，后端重置播放日志后写出首条 DEBUG 记录。外部构造 `PlaybackRequest` 时可填 `launch_timing: None`，此时只从启动后端开始计时，之前各段为 `None`。

- `before_worker_ms` 包括选择、读取偏好、提交异步任务和等待调度。
- `prepare_ms` 包括播放信息解析、轨道和字幕准备，不能直接视为 HTTP 往返时间。
- `handoff_ms` 从后台准备结束到新页面开始创建后端，包括页面调度和交接。
- `backend_start_ms` 计到后端启动函数返回，媒体加载仍可异步进行。
- `outcome="frame"` 表示页面收到并接纳一张新画面。`after_submit_ms` 从启动或跳转命令返回算起，`elapsed_ms` 为该次打开或跳转的总时长。这个时刻不代表物理显示或扬声器发声。

每次实际提交跳转会结束上一个待测区间，未执行的预览不计入。失败、拒绝、结束或关闭不能算作成功出画。源解析失败可在原日志中看到 `playback source preparation failed`。已取消或迟到的任务不会为其他页面写入起播时间。诊断不启动额外定时器，未完成的测量不会被填为零。

## 引擎接口

`BackendLoadRequest` 传递媒体地址、请求头、初始位置、轨道选择及缓存配置。
`BackendControl` / `BackendCommand` 控制播放，`BackendEvent` 返回状态与诊断信息，
`BackendControl::video_output()` 返回不透明的 `VideoOutput`，用于创建
`VideoPresenter`。应用无法访问内部队列、原始解码帧、FFmpeg 指针或 Vulkan 句柄。

所有公开类型从 `tiny_playback` 根部导出；`backend`、`render_host`、
`video_presenter` 等实现模块均为私有模块。公开接口的私有类型泄漏由编译器 lint
检查，外部集成测试和编译失败文档测试验证接口可用性与封装。

引擎的普通、构建和测试依赖均不包含 GPUI，也不直接依赖 `image`。
轨道标签使用 `String`，图像接口提供 CPU 像素、CoreVideo 缓冲或外部纹理租约，不依赖应用窗口、主题、
Emby 客户端或用户配置存储。
线程、队列、背压、会话代次与帧生命周期保持原来的实现；应用的
`ShutdownOrder` 仍先释放 presenter，再释放 backend。

最小接入示例见 `crates/tiny-playback/examples/headless.rs`：

```sh
cargo run -p tiny-playback --locked --example headless -- /path/to/video.avi
```

示例仅使用公开接口，在最多 30 秒内消费视频帧，不创建窗口。Linux 和 Windows 的 YUV/HDR 视频仍可能使用 Vulkan/libplacebo。macOS 的默认目的地输出 BGRA，若选择 VideoToolbox 则需要显式回传。窗口使用 `VideoDestination::core_video()`。

## 播放页加载图标

调试日志中的 `playback loader changed` 来自播放页绘制路径。`reasons` 同时列出参与本次
显示决策的条件。`switching_episode` 表示切集，`missing_frame` 表示尚无可见画面，
`buffering` 表示后端缓冲，`seek` 表示跳转且没有保留旧画面，`cache` 和 `output`
分别表示缓存暂停和输出再缓冲。用户主动暂停会屏蔽后两项。片尾只保留切集提示，错误优先显示。

原因集合变化时记录 `previous` 和该组合持续的 `previous_ms`。`reasons=None` 表示本次绘制
已收起图标，若错误替换了图标则 `showing_error=true`。相同组合持续期间不重复记录。
页面销毁可能没有最后一次收起记录。该日志描述应用提交的界面状态，不能确认屏幕合成结果。

## 输出再缓冲状态

引擎通过 `OutputRebufferingChanged` 独立上报输出再缓冲等待。即使输入缓存没有触发暂停，
播放页也会在输出因数据不足而停止时显示 loading，并保留当前画面；用户主动暂停时收起提示。
缓存回填、首帧和 `Buffering(false)` 不会提前清除此状态，输出满足恢复条件并完成音频预填后
才结束等待。内部音频重对齐或解码恢复取消旧的再缓冲等待时，即使保留会话 ID，
也会通知播放页清除该等待；用户跳转更换会话时按新会话重新上报状态，播放结束或失败时清除等待。

## 起播音画同步等待

在调试日志中查找 `FFmpeg output gate initial-sync decision`，按 `session_id`、
`seek_generation` 和 `target` 区分各次尝试。`sync_elapsed_ms` 从本次首次检查音画同步条件
开始计时，`reason_elapsed_ms` 表示当前 `blocked_on` 已持续多久。原因改变时，
`previous_reason` 和 `previous_reason_ms` 给出前一段等待及其时长。计时使用单调时钟，
调度器重置或跳转代次、目标变化时重新开始。取消时最后一段等待可能没有结束记录。

例如，`no_video_frame` 表示输出队列还没有可用画面，期间可能正在下载、解封装或解码。
随后出现 `demux_cache` 表示正在等待缓存条件满足，可对照 `initial_prefetch_target_ms`
和以纳秒计的 `demux_min`。`none` 表示允许开始音画提交，首帧渲染仍需查看展示器日志。
这些时间只覆盖输出端的观察区间，不能直接当作点击到首帧耗时。

等待原因、音视频起点、预取目标或跳转代次改变时立即记录。仅缓冲量、唤醒来源或
`output_generation` 变化时，每隔至少 500 ms 汇总一次，使用当次检查的最新值。
音频包入队也会更新 `output_generation`，不能用它统计跳转次数。

## Demux 慢读日志

`av_read_frame` 单次耗时达到 200 ms 时记录慢读事件。`read_phase` 区分 `startup`、
`seek_preroll` 与 `steady`；启动或低层 seek 后，只有首个有效数据包被当前输入代次的缓存
接纳，才结束首包等待。重试、被取消的流和重复包不会重置等待时间，也不会提前结束该阶段。

首包等待累计不足 2 秒且读取成功时，以 DEBUG 记录 `startup_read` 或 `seek_preroll_read`。
累计等待达到 2 秒后，若未处于缓存暂停且前向缓存不超过 250 ms，仍以 WARN 记录
`first_packet_delayed`；正常读取阶段同样保留 `low_water_stall` 告警。
已有超过 250 ms 的前向缓存或处于缓存暂停时，沿用原有 DEBUG 分类。读取错误不享有
成功首包的宽限，实际错误继续由现有重试及错误处理流程上报。

日志同时包含 `first_packet_wait_ms`、本次读取的 `demux_input_generation` 和当前缓存的
`current_demux_input_generation`。
跨 seek 后已失效的旧读取归为 `superseded_input`，以 DEBUG 记录，避免将新位置的空缓存
归因于旧读取。慢读事件在本次包入队之前记录；缓存为空或读取成功均不能单独证明画面卡顿
或渲染成功，仍需结合解码、输出缓冲和渲染日志判断。

## 下载速度统计

播放页右上角每秒更新一次 HTTP 下载速度。自带 HTTP 缓存使用下载线程的速率；
缓存启动失败而退回 FFmpeg 原生 HTTP 读取时，使用原生 AVIO 的累计输入字节计算速率。
因此缓存模式设为“自动”或“启用”也能显示原生回退后的速度。
没有新增网络读取时显示 `0 B/s`，尚未取得输入统计时显示 `—`。
控制栏隐藏时停止定时刷新，再次显示时重新采样；本地文件不显示下载速度。

## 视频解码策略

默认使用 `Auto` 模式，按当前选择的 GPU 和平台依次尝试：

| 平台 / GPU | 候选顺序 |
| --- | --- |
| Linux NVIDIA | Vulkan → VA-API 映射 Vulkan → 软件解码 |
| Linux 非 NVIDIA | VA-API 映射 Vulkan → Vulkan → 软件解码 |
| Windows | Vulkan → 软件解码 |
| macOS | VideoToolbox → 软件解码 |

[macOS Metal 播放](gpui-video-macos.md)在用户设置和开发设置中使用相同的解码策略。`TINY_HWDEC` 可设为 `auto`、`videotoolbox` 或 `off`。窗口优先直采 VideoToolbox 表面，无法直采的 HDR 帧按需下载后复用软解的 P010 上传路径。两者都由 Metal 执行 HDR 处理。无窗口的 BGRA 输出仍在 CPU 上映射到 SDR。下文的 Vulkan 与 VA-API 说明适用于 Linux 或 Windows。

Linux 开发设置的“自动”使用 `AutoWithCopyback`（配置值 `auto_with_copyback`），在
软件解码候选之前保留 VA-API 回传内存。普通 Auto 不尝试回传内存。两种策略均随偏好保存，
打开另一种设置窗口不会切换策略，恢复和 seek 保持原候选列表与策略。

通过选中 Vulkan physical device 的 vendor ID 判断 NVIDIA，不扫描整机显卡列表。
VA-API 匹配同一 GPU 的 DRM render node；指定 `TINY_VAAPI_DEVICE` 时 Auto 的 Vulkan
设备也从该 DRM 节点派生。设备选择未知时使用非 NVIDIA 顺序；无法匹配节点则跳过
对应 VA-API 候选，Vulkan 不可用时允许由 FFmpeg 选择默认 VA-API 设备。
每个硬解候选严格协商硬件帧，不能在候选内部静默软解。打开失败、格式协商失败、
VA-API 映射及硬件渲染失败会继续消耗当前播放的候选列表，重新定位输入并同步音轨和字幕。
普通坏包和队列背压沿用原有处理，不直接触发后端切换。HEVC 有界恢复先重开实际生效的
硬件后端，耗尽后继续下一候选，通过缓存重放或定位恢复。Seek 不重置已尝试的候选，
重新打开视频才重新选择。回退不修改保存的 Auto 偏好；播放信息上报实际后端。

可通过 `TINY_HWDEC` 覆盖默认策略：`auto` 使用上述普通 Auto 行为，`auto-copy` 使用开发 Auto，
`off` 强制软件解码，
`vulkan` 或 `force-vulkan` 强制 Vulkan 硬解并禁止显式软解回退。
软件解码后的常见 YUV 帧仍经由 Vulkan/libplacebo 处理。

Linux 上，libplacebo 自建设备的渲染器可在同一进程内复用已编译的着色器等对象，减少切集时的重复编译。缓存绑定到首个有效的 GPU UUID，标识未知、设备不同或导入 FFmpeg 解码设备时跳过。缓存对象数据总量上限为 1 MiB，单个对象上限为 256 KiB，另有管理开销。该缓存不保留视频帧或 Vulkan 设备，不写入磁盘，退出应用后释放。

Linux 实验选项 `TINY_PLAYER_VAAPI_PREWARM=1` 默认关闭。在窗口中通过 HTTP(S) 续播 VA-API 回传的 8 位 H.264 视频时，若流信息与初始视口已知且符合 SDR 条件，播放器可在首次画面到达前利用渲染线程预热上述缓存。每个进程最多尝试一次。临时渲染器按两个方向的缩放比例处理一张 256×256 的 NV12 黑帧，结果不会提交给窗口或计入播放进度。真实帧和设备预热优先于未开始的任务。已进入驱动的调用无法中断，快速起播、退出或改变窗口大小时可能增加延迟。不同的缩放滤镜、设备和色彩设置可能导致缓存未命中。取消该变量即可禁用。

Linux 新增显式 `HardwareDecodeMode::ForceVaapi`（配置值 `force_vaapi`）：
`TINY_HWDEC=vaapi`、`force-vaapi` 或 `vaapi-copy` 选择 VA-API 回传路径。
`TINY_VAAPI_DEVICE` 可指定 DRM render node；未设置时由 FFmpeg 自动选择。
引擎选择具有 VA-API 硬件配置的解码器（包括绕过软件专用的 AV1/dav1d 默认解码器），
在解码 worker 接收输出时立即执行 `av_hwframe_transfer_data`，并复制帧属性及 side data。
异步队列只保留 CPU 帧，不长期占用 VA-API surface；surface 额外预留为 6 帧。
回传显式保留源像素格式，P010 不经过 8 位中间帧；不支持的格式明确报错。
转换结果沿用 `RawVideo` 和 libplacebo。输入端没有共享解码设备，输出端仍可使用 DMA-BUF。
强制格式协商不接受软件输出；HEVC 有界恢复保留 VA-API 后端，重开后直接重放，
无需等待 Vulkan 解码设备预热。强制模式失败时不回退软件，开发 Auto 将 VA-API 回传作为独立候选。
播放信息通过 `PlaybackVideoInfo::hardware_decode_backend` 上报解码器使用的后端，
面板中 VA-API 回传路径显示 `HW: vaapi-copy`，Vulkan 硬解显示 `HW: vulkan`。
`Display / Context: vulkan` 表示渲染后端，使用 VA-API 或软件解码时仍为 Vulkan。

Linux 性能路径 `HardwareDecodeMode::ForceVaapiVulkan`（配置值 `force_vaapi_vulkan`）
由 `TINY_HWDEC=vaapi-vulkan` 或“强制 VA-API（映射 Vulkan）”选择：

- 从 VA-API 设备派生 Vulkan 设备并预热 libplacebo。通过 FFmpeg 的 `READ | DIRECT` 将 VA surface 映射为 DRM PRIME，保留 AVFrame 引用。
- [输入适配器](../crates/tiny-playback/src/libplacebo/dmabuf.rs) 检查 NV12/P010 的平面格式、对象、偏移、行跨度及 modifier。线性平面还检查最后一行能否放入对象。libplacebo 逐平面导入，完成读取后才能归还 VA surface。
- Linux 共享输出提交时间线信号后，在渲染线程上用 `pl_tex_poll(..., 0)` 检查先前的输入。所有平面都空闲后才销毁纹理并释放对应的 AVFrame 引用。待回收队列最多保留两帧，含当前提交。若两帧仍忙且有新提交，只等待最早的一帧。暂停或播放结束后，线程每空闲 50 ms 检查一次，队列清空后停止定时唤醒。清理输出池、部分导入失败和销毁设备时仍同步保证资源安全。
- 队列持有 GPU 帧及 VA surface；映射 AVFrame 附带引用计数租约，跨解码、准备、调度、呈现队列和渲染器统计实际存活映射。达到 8 帧后暂停送包，释放最后一个引用后恢复；控制命令不受此背压阻止。额外 surface 预留为 16，使用单解码线程，为 DPB、最多 4 个已送包和异步输出留出空间，兼容 NVIDIA VA-API 的 32 个解码 picture 限制；回传模式仍为 6。HEVC 重开保持 GPU 映射模式，并等待派生 Vulkan 设备预热后重放。
- 直接映射需要 `VK_KHR_external_memory_fd`、`VK_EXT_external_memory_dma_buf` 和 `VK_EXT_image_drm_format_modifier`。强制模式沿用原有的解码错误策略。输出共享失败只影响显示方式。

输入、输出分别协商。Linux 窗口在支持时通过 [DMA-BUF 输出池](gpui-video-dmabuf.md) 采样 libplacebo 的最终 BGRA8。直接映射与 GPU 输出同时成功时，应用无需将整帧视频像素下载到 CPU。VA surface 同步、色调映射、GPU 合成和显示仍有开销。

真机检查需要 FFmpeg 的 VA-API 支持、系统 VA-API 驱动、DRM render node 访问权限及
可用的 Vulkan 渲染设备：

```sh
vainfo --display drm --device /dev/dri/renderD128
TINY_HWDEC=vaapi TINY_VAAPI_DEVICE=/dev/dri/renderD128 \
  cargo run -p tiny-playback --locked --example headless -- /path/to/video.mkv
```

下述显式硬件测试检查 NV12/P010 回传、BGRA 渲染、暂停、前后 seek、恢复播放、EOF
及停止；需要 GPU，默认测试套件将其标为 ignored：

```sh
TINY_VAAPI_DEVICE=/dev/dri/renderD128 \
  cargo test -p tiny-playback --locked vaapi_playback -- --ignored --nocapture
```

GPU 映射模式的测试另外断言输出是 Vulkan GPU 帧，并覆盖相同播放操作及两种 demux 缓存策略：
硬件用例使用公开生成素材的二十秒无损循环版本，暂停 seek 按新会话与目标 PTS 验证，
恢复后四倍速排空至 EOF；默认无 GPU 的软件用例仍使用四秒原始素材。

```sh
TINY_HWDEC=vaapi-vulkan TINY_VAAPI_DEVICE=/dev/dri/renderD128 \
  cargo run --locked
TINY_VAAPI_DEVICE=/dev/dri/renderD128 \
  cargo test -p tiny-playback --locked vaapi_vulkan_playback -- --ignored --nocapture
```

信息面板应显示 `HW: vaapi-vulkan`；日志应出现 `created VA-API Vulkan DMA-BUF mapping device`、
`initialized direct VA-API to Vulkan frame mapping` 以及颜色转换日志的 `path: "vaapi-vulkan"`。
无 GPU 的默认测试覆盖直接映射标志、HDR/时间属性、排队帧持有源 surface 的引用、映射失败清理及帧池切换。

## Vulkan 共享队列兼容

FFmpeg 创建的 Vulkan 设备通过 `VulkanDecodeDevice` 保留 `queue_flags`，导入 libplacebo
时将其传给 graphics、compute、transfer 队列；回退到 graphics 的队列使用同一创建 flags。
这些是 `VkDeviceQueueCreateFlags`，与队列的 graphics/compute/transfer 能力位不同。
内部同步队列必须通过 `vkGetDeviceQueue2` 使用原始创建 flags 获取，否则可能得到空队列，
在首次 `vkQueueSubmit2` 时崩溃。

Linux 本地开发可先运行 `python3 -B scripts/prepare-linux.py`，在 `target/linux-native/`
准备与发布包相同的 libplacebo v7.387.0，并生成本机 Cargo 环境配置。随后普通
`cargo run --locked` 和测试命令都会使用匹配的头文件及运行库。脚本不替换系统库，
也不覆盖其他工具生成的 Cargo 配置。重新准备前若已有自定义配置，需自行合并对应库路径。
预热及渲染完成日志包含 `succeeded`，任务完成或首帧入队均不代表图像渲染成功。

构建按头文件字段探测能力，兼容发行版回移补丁：FFmpeg 8.1 没有 `queue_flags`，使用零值；
libplacebo API 365 开始提供 `pl_vulkan_queue.flags`。旧 libplacebo 遇到非零创建 flags 时，
在调用设备导入前返回明确错误，由现有播放流程回退或报错，不进入不安全的队列提交。
Linux 与 Windows 发布包均使用包含取队列及导入 flags 修复的稳定版 v7.387.0。

无 GPU 的默认测试检查创建 flags 与能力位的区别、全部队列与 graphics 回退的 flags 保留，
以及旧 libplacebo 的导入前拒绝。以下显式测试需要 FFmpeg 9、支持内部同步队列的 GPU/驱动
和 libplacebo API 365+，实际创建 flags 必须包含内部同步位；零值会使测试失败：

```sh
cargo test -p tiny-playback --locked vulkan_import_renders_internally_synchronized_queues -- --ignored --nocapture
```

该测试上传 NV12/P010 图像、导入 FFmpeg 设备并渲染读回，无需实际视频解码；
它不能替代真实 GPU 上的桌面播放验收。

## 按需重绘与 HDR 峰值检测

下列开关通过环境变量设置，默认开启。修改后需重启播放器。

| 环境变量 | 默认行为 | 设为 `0` |
| --- | --- | --- |
| `TINY_PLAYER_ON_DEMAND` | 收到视频输出通知后驱动呈现器，画面或可见状态变化时重绘 | 播放期间按 GPUI 动画帧轮询和重绘 |
| `TINY_PLAYER_DOVI_LEVEL1` | 采用 Dolby Vision Profile 5 的有效 Level 1 峰值和平均亮度 | 忽略 Level 1，恢复 GPU 峰值检测，保留 Dolby Vision 颜色变换 |
| `TINY_PLAYER_DELAYED_PEAK` | 对仍需检测峰值的 PQ 输入设置 `pl_peak_detect_params.allow_delayed` | 对这些输入使用 libplacebo 默认的同步检测 |

`VideoPresenter::set_wakeup` 为当前输出队列注册唤醒回调。视频入队、预热请求、预热完成和渲染结果发布都会在释放队列锁后发出信号。Linux 首次导入进入等待状态时也会通知呈现器，有空槽即可继续提交一帧。回调在生产线程上运行，只应发送非阻塞通知。注册后主动检查一次已有工作。未注册回调的调用方仍可直接轮询。

GPUI 播放页只保留一个待处理的通知。播放中若 40 ms 没有视频通知，仍会处理字幕、跳转、错误及结束等事件。隐藏控件时的进度和缓存更新通常只改变状态，加载提示发生变化时会重绘。暂停且没有待处理工作时只监听新结果，缓存活跃时保留 250 ms 检查。鼠标、键盘、控制条和加载动画仍可独立触发绘制。

Dolby Vision Profile 5 的源亮度范围和 Level 1 场景亮度分别处理。参考 [mpv 0.42 的 FFmpeg 元数据映射](https://github.com/mpv-player/mpv/blob/b0841e8c4d156b8403dc1876c4cbd9011eb583f3/video/mp_image.c#L1209-L1224)，引擎从 [FFmpeg 扩展块](../crates/tiny-playback/src/ffmpeg_dovi.rs)或[当前帧的 RPU](../crates/tiny-playback/src/libplacebo/dovi.rs)读取最大、平均 PQ 码值，除以 4095 后写入 libplacebo 的 `max_pq_y` 和 `avg_pq_y`。仅接受非零平均值及顺序正确的 12 位亮度数据。有有效数据时跳过该帧的 GPU 峰值统计，保留重塑、色调映射、色域映射和抖动。场景亮度来自片源，可能与 GPU 估算的明暗效果有差异。

HDR10 和缺少有效 Level 1 的 Profile 5 帧继续使用峰值检测，不复用上一场景的 Level 1。延迟检测结果尚未就绪时，libplacebo 可沿用已有亮度信息。片头、跳转或明暗突变后，亮度调整可能短暂滞后。SDR 不启用延迟峰值检测。Linux DMA-BUF、Windows D3D11 共享纹理及 BGRA 回读路径共用这套设置。[Linux 全屏过渡](gpui-video-dmabuf.md#全屏切换)单独调整纹理尺寸与缩放滤镜。

## 播放页画面交付间隔

开启 DEBUG 诊断后，播放页用单调时钟观察接收到不同画面的时间间隔。已有首帧后，若轮询发现至少 500 ms 没有新画面，记录一次 `video delivery gap`，`delivered=false`。收到下一张不同画面时记录 `delivered=true` 和完整间隔。若页面本身长时间没有轮询，可能只有后一条。`empty_polls` 是这段时间内未收到新画面的轮询次数。队列、渲染和缓存标记仅描述采样时刻，`dropped_total` 是输出累计值。

等待首帧、用户暂停、跳转、切集、结束和清空画面会中断计时。缓存暂停与输出再缓冲仍参与观察。低帧率、后台窗口、页面调度和媒体供给都可能产生长间隔。该日志不能单独证明解码丢帧、网络中断或屏幕停顿。诊断复用现有轮询，不触发重绘或恢复操作。

## 视频渲染分阶段计时

开启[播放调试日志](settings.md#播放调试日志)，用同一视频依次进行窗口播放、双击全屏、退出全屏。每段保持至少 5 秒，在打开下一部视频前保存日志。也可以在仓库根目录只收集渲染与视频输出事件。

```sh
RUST_LOG=tiny_player::player::page::video_updates=debug,tiny_playback::libplacebo::timing=debug,tiny_playback::libplacebo::scaling=debug,tiny_playback::video_presenter=debug,tiny_playback::backend::ffmpeg::playback_loop::video_output_gate=debug \
  cargo run --release --locked > tiny-render.log 2>&1
```

### 播放页面

搜索 `video page redraws`。页面绘制时每隔约 2 秒汇总一次，`on_demand` 标识重绘模式。`redraws` 和 `redraw_hz` 统计页面构建次数及频率，`new_frames` 和 `video_fps` 按页面采用的新图像 ID 计数。它们不包含显示器实际扫描输出信息。比较相同分辨率、缩放和控件状态下的连续播放区间，跳过跨暂停和切屏的统计窗口。

### 输出丢帧

搜索 `VO dropped video frame`，按 `vo_push_result` 区分原因。`incoming_pts_ns` 是本次入队请求的时间戳。`vo_dropped_frames` 为当前会话的累计输出丢帧数。

- `DroppedOldest` 表示三个位置已经占满，淘汰最旧的一帧并接收本次请求。此时丢掉的帧早于本次请求。
- `DroppedBacklogged` 表示渲染线程忙，队列非空，本次请求是非关键帧，且满足提前丢弃条件。若已有待处理渲染请求，沿用最近一帧至少 50 ms 或平均耗时至少 33 ms 的条件。若没有待处理请求，需同时满足队列中已有至少两帧和平均耗时至少 33 ms。单帧尖峰仍会触发流量控制。首次导入时，即使上一次渲染较慢，只要队列里仅有一帧，仍在显示期限内的新帧也会保留。

Linux DMA-BUF 在切屏及全屏播放期间启用按显示截止时间选帧。音频时钟和独立视频时钟都将时间轴映射到单调时钟，按倍速换算目标时刻与显示结束时刻。因片源间隙延长的画面保留时间只推迟显示结束，不会放宽缩放控制器的帧预算。

开启该策略后，仍在显示期限内的新帧可跳过 `DroppedBacklogged` 的提前丢弃，三帧容量限制照常生效。渲染器取得空位后，仅当队首非关键帧已过期、同尺寸的后一帧也已到显示时刻，且最近 100 ms 内交付过画面，才跳过旧帧。只有一帧、缺少时间信息、启动或跳转后的首次交付、暂停预览和防停顿的强制刷新均受保护。

搜索 `VO skipped expired frames before rendering` 查看提交前跳过的帧数 `expired`。每一帧都计入原有累计输出丢帧数。切换全屏时计数不会清零。解码与上游时钟调度另有丢帧统计，仍应同时对照页面新帧率。

### 渲染线程

在 `video render stage timings` 中，`dovi_level1=true` 表示当前使用片源场景亮度，此时 `delayed_peak=false`。若为 `dovi_level1=false`，结合 `color`、`delayed_peak` 及 GPU 日志中的 `peak detection` 判断是否使用了检测路径。切换亮度来源时分组计时会重新开始。

搜索 `video render stage timings`。每组最多 30 帧，输入路径、颜色模式、源尺寸、输出尺寸、输出路径或采样设置变化时结束上一组。DMA-BUF 的 `size` 取自交付的纹理，即使全屏自适应调整分辨率也会反映实际尺寸。`scaling` 记录实际使用的[缩放档位](gpui-video-dmabuf.md#全屏自适应缩放)，`bilinear_chroma=true` 表示覆盖了色度上采样滤镜。新建槽位和失败的帧单独记录。渲染线程结束时输出剩余统计。将控制台的 `tiny_playback::libplacebo::timing` 级别调到 `trace` 可逐帧采样，适合短时排查。

`frames` 是分组帧数，`last_pts_ns` 是最后一个请求的视频时间戳。`render_total_ms` 是每帧占用渲染线程的平均耗时，`render_max_ms` 是组内最大值。下表各阶段是互斥的每帧均值，含线程等待，合计约等于 `render_total_ms`。对照帧预算时使用 `1000 / 片源帧率 / 播放倍速`，例如正常倍速下 23.976 FPS 对应约 41.71 ms。渲染线程以外的调度、GPUI 绘制和屏幕刷新不计入。

| 字段 | 计时范围 |
|---|---|
| `pool_prepare_ms`、`slot_new_ms` | 准备目标，尺寸变化时清理旧资源，以及分配新的共享纹理 |
| `slot_begin_ms` | 复用前归还共享纹理，提交同步依赖并准备渲染目标 |
| `input_prepare_ms`、`dovi_prepare_ms` | 输入的 DRM PRIME 导入、Vulkan 包装或软件帧上传，另计 Dolby Vision 元数据准备 |
| `pl_render_image_ms` | libplacebo 渲染调用，包含内部提交和同步等待 |
| `input_release_ms`、`pl_tex_poll_wait_ms` | 归还输入资源，单列 DMA-BUF 平面的零超时检查与必要的阻塞等待耗时 |
| `pl_vulkan_hold_ms` | 交出共享输出图像并提交时间线信号 |
| `output_import_ms`、`output_acquire_ms` | Linux 首次导入的提交、完成检查及图集登记，后续槽位复用的 GPUI 获取。Windows 发布 D3D11 纹理计入获取阶段 |
| `pl_tex_download_ms`、`bgra_ms` | CPU 输出的整帧读取、缓冲准备和通道转换 |
| `other_ms` | 其余工作，包括按需初始化渲染器 |

Linux 的 `DRM PRIME → DMA-BUF` 路径还记录三项组内计数。`input_queue_max` 是提交后待回收输入帧数的最大值。`input_queue_busy` 是仍有旧输入忙碌的提交次数。`input_queue_waits` 是队列满后转入阻塞等待的次数。后两项按帧计数，单帧有多个平面也只计一次。它们与输出丢帧分别统计。空闲期间的回收不占用任何一帧的计时。

`output_import_pending_ms` 单独记录 Linux 异步首次导入期间帧暂停处理的时间，含等待队首交付、线程休眠或处理后续帧的时间。它与其他帧的工作可以重叠，不计入 `render_total_ms`、渲染线程背压或上述阶段合计。单帧日志中两者之和近似从开始处理到结果发布的耗时。同步对照时，等待耗时归入 `output_import_ms`。复测方法见 [首次导入对照](gpui-video-dmabuf.md#首次导入对照)。

`delayed_peak=true` 表示本次渲染使用了允许延迟的检测参数。此时 `pl_render_image_ms` 可以远低于 GPU 实际执行时间。对照下面的异步 GPU 样本、页面新帧率、输出丢帧增量及回读字节数判断效果。

### GPU 着色器

搜索 `libplacebo GPU pass timings`。开启调试日志后，首帧及每隔 15 个请求记录一次 libplacebo 提供的着色器计时。全屏自动调档会逐帧读取可用的计时数值，无需逐帧格式化着色器说明。每条记录包含阶段序号 `pass`、着色器名称 `shader` 和标识 `signature`。

- `callback_interval_ms` 是渲染线程从上次回调到本次回调的间隔，首个阶段从进入渲染调用开始。若峰值检测之后的间隔很长，应检查后续色调映射读取峰值结果时是否等待前序 GPU 工作完成。
- `gpu_last_ms`、`gpu_average_ms` 分别是该着色器最近可用样本和历史均值。结果异步返回，同一标识可跨分辨率复用。`observed_pts_ns` 只标出读取结果时的请求。`samples=0` 表示暂无有效样本，此时省略这两个耗时字段。
- GPU 执行与渲染线程可能重叠。回调间隔已经包含在 `pl_render_image_ms` 内，GPU 时间也应单独解读。

Linux 可使用 [DMA-BUF 离屏测试](gpui-video-dmabuf.md#验证) 对照输出尺寸变化，排除原生窗口显示和网络环境的影响。

## 图像与应用适配

窗口使用 `VideoPresenter::render_frame` 和 `VideoDestination`。返回的 `PresentedFrame` 可以是 BGRA 图像、macOS CoreVideo 表面、Linux DMA-BUF 帧或 Windows 共享纹理帧。
[播放页](../src/player/page/render.rs)在逻辑视口中按片源宽高比排除黑边，再按 GPUI 绘制图像时的规则把画面四边对齐到设备像素。输出请求的宽高各自不超过片源尺寸。150% 缩放下，占满 2560 × 1440 逻辑视口的 4K 片源请求 3840 × 2160，1080p 片源请求 1920 × 1080。窗口跨屏时按当前缩放系数重新计算。Linux DMA-BUF 在切屏过渡和持续过载时可以临时使用较小的纹理，字幕和控件仍按窗口布局绘制。
[Linux 适配器](../src/player/image_resources/dmabuf.rs) 将引擎导出的 DMA-BUF 和时间线 FD 导入 GPUI。
[Windows 适配器](../src/player/image_resources/win32.rs) 由 GPUI 分配 D3D11 纹理和栅栏，再由引擎将两枚 NT 句柄导入 Vulkan。
两种路径共用三槽输出池和场景帧引用，每个槽位只在创建时传递句柄。播放线程须先取得独占引用，再等待图形队列归还资源。
具体同步及回退条件见 [Windows 视频输出](gpui-video-win32.md) 和 [Linux 视频输出](gpui-video-dmabuf.md)。播放信息的 `Video Path` 和 `Rendered` 来自 `VideoPresenterSnapshot.output`。

`VideoPresenter::render_if_needed` 返回 `Option<BgraImage>`。图像拥有紧密排列、
自上而下的 BGRA8 字节，alpha 为非预乘形式；构造时校验非零尺寸、溢出和字节长度。
像素尺寸可以小于视频源尺寸，布局与宽高比仍使用视频元数据。
HDR/Dolby Vision 映射和 Vulkan 渲染继续在引擎线程内完成，现有 CPU 回读路径不变。

`BgraImage` 不实现 `Clone`，应用通过 `into_bytes()` 接管像素分配。
`src/player/image_resources.rs` 将其包装为 GPUI `RenderImage`，视频适配不复制整帧。
GPUI 使用的 `RgbaImage` 容器实际承载 BGRA 字节，适配时不交换颜色通道。

位图字幕通过 `SharedBgraImage` 共享不可变像素，克隆不复制数据，相等性比较对象身份。
引擎负责字幕时间轴、内容与画布坐标；应用负责文字排版、位置、缩放与叠加绘制。
应用仅缓存当前字幕所需的 GPUI 图像：新图像首次显示时复制像素，重复事件和跨 cue
复用同一对象时沿用缓存，绘制时不重建图像。退出、切轨成功、播放失败或页面释放时
回收不再使用的缓存；切轨失败保留原字幕。图集清理保留两次帧回调的延迟。

## 缓存目录

应用在提交播放请求或更新缓存配置时，通过 `src/player/cache.rs` 注入
`PlaybackCacheConfig.fallback_cache_dir`。该字段仅用于运行时，不写入用户配置。
HTTP 和 demux 两层独立解析目录，优先级均为：

1. 用户显式设置的 `cache_dir`。
2. 对应的 `TINY_HTTP_CACHE_DIR` 或 `TINY_DEMUX_PACKET_CACHE_DIR` 环境变量。
3. 应用提供的默认目录（继续使用 `~/.cache/tiny-player`）。

独立使用引擎时，由调用方提供目录；三者均未提供时不创建磁盘缓存。
内存缓存及已有的磁盘缓存预算、删除策略保持原有规则。

## 构建与验证

`crates/tiny-playback/build.rs` 负责 libplacebo 和 FFmpeg Vulkan 绑定及原生库探测，
绑定从引擎包自己的 `OUT_DIR` 引入。根 `build.rs` 保留 Windows 图标与版本资源。
两个包的版本和许可证保留为各自清单中的具体值；现有打包脚本仍读取根应用包元数据。

```sh
cargo build --locked
cargo test --workspace --locked
cargo test -p tiny-playback --locked
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
```

单独测试引擎仍需要 FFmpeg、libplacebo、Vulkan 和音频编译依赖，无需 GPUI。
可使用 `cargo tree -p tiny-playback --locked --edges normal,build,dev`
核对引擎依赖边界。根应用仍使用 GPUI。
Arch 的检查步骤以及 Windows 脚本的 Check、Test、Clippy 模式覆盖整个工作空间。
运行 `cargo run --locked` 仍启动根包应用；发布产物名称和资源目录不受拆分影响。
