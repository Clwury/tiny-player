# 方案 A · GPUI Fork + DMA-BUF 双设备输出

[方案对比与实测](gpui-video-comparison.md) · [方案 B · 共享 VkDevice](gpui-video-shared-vkdevice.md)

**适用场景**　希望保留 tiny-playback 的解码设备、预热与后台渲染线程，同时让 Linux 上的 GPUI 直接采样 libplacebo 的输出。Linux 窗口默认尝试此路径，Windows 窗口使用 [D3D11 共享纹理](gpui-video-win32.md)。原有无窗口接口继续使用 CPU BGRA。

## 共享哪一块内存

在同一块物理 GPU 上，播放引擎和 GPUI 各自持有一个 Vulkan 逻辑设备。引擎分配可导出的 BGRA8 输出纹理，GPUI 导入同一块显存。**两个设备各有自己的 `VkImage`，底层存储只有一份。** 每个纹理槽位创建时导入一次，播放期间复用。

```mermaid
flowchart TB
    va["VA-API · DRM PRIME"] --> pl
    sw["软件 YUV · 上传"] --> pl
    subgraph engine["tiny-playback · 设备 A"]
        vk["Vulkan Video"] --> pl["libplacebo"]
        pl --> out["BGRA8 图像 A"]
    end
    out --- mem["DMA-BUF · 同一块输出内存"]
    mem --- tex
    subgraph ui["GPUI / wgpu · 设备 B"]
        tex["BGRA8 图像 B"] --> scene["视频、字幕和控件合成"]
    end
    out <-->|时间线信号量| tex
```

图中有两处可能使用 DMA-BUF，承担不同职责。

- **输入**　现有 [VA-API 映射器](../crates/tiny-playback/src/backend/ffmpeg/hw/vaapi/vulkan.rs#L88) 通过 `READ | DIRECT` 导出 DRM PRIME 帧。[libplacebo 输入适配](../crates/tiny-playback/src/libplacebo/dmabuf.rs) 导入 NV12 或 P010 的各平面，保留引擎的色彩处理。
- **输出**　本方案增加第二次共享。libplacebo 做完缩放和色调映射后，将单平面 BGRA8 交给 GPUI。原生 Vulkan Video 可以继续在 FFmpeg 的设备上解码与处理。软件 YUV 仍要上传一次。

兼容路径的 [输出纹理](../crates/tiny-playback/src/libplacebo/upload.rs#L404) 设置了 `host_readable`，随后 [下载到 CPU](../crates/tiny-playback/src/libplacebo.rs#L215)。新路径改用可导出的目标纹理池，绕过这次下载和 GPUI 的整帧上传。现有 CPU 输出继续服务于无窗口调用和兼容路径。

离屏对照中，本机 AMD 核显的每帧耗时中位数为 1080p **8.33 ms**、4K **23.21 ms**。两个尺寸的输出 modifier 均为 `0x200000000401b03`，行跨度分别为 7680 和 15360 字节，偏移均为 0。这些值仅用于核对本次运行，其他设备应读取实际导出的布局。

## 设备与格式协商

在开始 GPU 输出前完成一次端到端试导入。GPU 型号相同、扩展可枚举，均不足以证明指定布局可以共享。

| 检查项 | 建议的启用条件 |
| --- | --- |
| 设备身份 | 从两端取得 `deviceUUID` 和 `driverUUID`，首版限定同一物理设备、同一驱动。混合显卡不匹配时关闭此路径 |
| 引擎设备 | 继续使用 [FFmpeg 设备导入逻辑](../crates/tiny-playback/src/libplacebo.rs#L311)，保留实际扩展、队列创建标志及锁回调。检查 libplacebo 的纹理导出能力 `PL_HANDLE_DMA_BUF` 和同步对象导出能力 `PL_HANDLE_FD` |
| GPUI 设备 | 创建时确保启用 `VK_KHR_external_memory_fd`、`VK_EXT_external_memory_dma_buf`、`VK_EXT_image_drm_format_modifier`、`VK_KHR_external_semaphore_fd` 及时间线信号量能力 |
| 纹理布局 | 选择两边都支持的格式、用途和 DRM modifier。首版限制为可渲染、可采样、只有一个内存平面的 BGRA8，按实际行跨度和偏移导入 |
| 同步 | 确认生产者可导出且消费者可导入 `OPAQUE_FD` 时间线信号量，实测双方都能等待和递增同一计数器 |

本机 wgpu 默认设备缺少 `VK_KHR_external_semaphore_fd`，原型在创建设备时通过 Vulkan HAL 补充。普通 GPUI 窗口应能在该扩展缺失时正常创建。

设备匹配约束见 [Vulkan 外部队列族定义](https://docs.vulkan.org/refpages/latest/refpages/source/VK_QUEUE_FAMILY_EXTERNAL.html)。[wgpu-hal 31 的 DMA-BUF 导入接口](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Device.html#method.texture_from_dmabuf_fd) 只支持单平面。还需查询 [DRM modifier 的内存布局](https://docs.vulkan.org/refpages/latest/refpages/source/VK_EXT_image_drm_format_modifier.html)，有些布局会使用辅助平面。

## 槽位和句柄的所有权

每个渲染器按需分配，当前池最多三个槽位。按输出尺寸和格式建池，窗口缩放、GPU 切换或设备重建时创建新一代池。容量取决于在途帧数和实际显存预算。

| 时机 | 引擎交给展示适配层的内容 | 持有与释放 |
| --- | --- | --- |
| 建池 | 设备标识、池代次、槽位、宽高、格式、modifier、逐行字节数、偏移、内存 FD 和信号量 FD | libplacebo 持有原始输出纹理。交给导入方的是具有明确所有权的 FD |
| 每帧 | 会话代次、池代次、槽位、帧序号或 PTS、可读信号值，以及持有该帧的对象 | 页面引用仍存活时阻止引擎覆盖，逐帧无需发送 FD |
| 退役 | 最后一次采样完成的信号值，或未展示帧的回收结果 | 最后一个场景释放引用且 GPU 使用结束后，才可回收或重建 |

引擎通过 `pl_tex_create` 创建可导出目标，设置 `renderable`、`sampleable` 和 `export_handle = PL_HANDLE_DMA_BUF`。读取 `shared_mem` 的实际布局，复制仍归 libplacebo 持有的内存 FD。通过 `pl_vulkan_sem_create` 导出对应的信号量 FD。

GPUI 的 Vulkan 适配层用 `texture_from_dmabuf_fd` 导入内存，用 `vkImportSemaphoreFdKHR` 导入时间线信号量。应在成功导入时将 FD 所有权交给 Vulkan，失败时按接口契约清理剩余句柄，避免双重关闭。详见 [内存 FD 所有权](https://docs.vulkan.org/refpages/latest/refpages/source/VkImportMemoryFdInfoKHR.html) 和 [信号量 FD 所有权](https://docs.vulkan.org/refpages/latest/refpages/source/vkImportSemaphoreFdKHR.html)。

## 一帧如何从引擎交给 GPUI

每个槽位单独使用一个时间线信号量。`n` 从 0 开始，按该槽位的使用次数递增。首轮由 libplacebo 创建并持有可写纹理。

| 步骤 | 操作 | 槽位状态 |
| --- | --- | --- |
| 1 | 首轮直接写入。复用时调用 `pl_vulkan_release_ex`，等待上轮返回的 `2n` | 引擎可写 |
| 2 | `pl_render_image` 完成颜色转换，`pl_vulkan_hold_ex` 交到 `VK_QUEUE_FAMILY_EXTERNAL`，布局为 `GENERAL`，发出 `2n+1` | 等 GPUI 接收 |
| 3 | GPUI 等待 `2n+1`，执行获取屏障，从外部队列族转到图形队列族，布局转为 `SHADER_READ_ONLY_OPTIMAL` | GPUI 可采样 |
| 4 | 通过 `PolychromeSprite` 采样视频，随后叠加字幕与控件 | GPUI 持有 |
| 5 | 最后一次采样后执行释放屏障，恢复 `GENERAL` 和外部队列族，发出 `2n+2` | 可归还给引擎 |

**首次导入**　每个新槽位首次使用时，[窗口适配器](../src/player/image_resources/dmabuf.rs) 调用 `begin_import` 导入两个 FD、提交获取屏障，并保存该次提交的 `SubmissionIndex`。渲染线程用零超时查询这次提交。只有 GPU 确认完成后，才用 [create_texture_from_hal](https://docs.rs/wgpu/31.0.1/wgpu/struct.Device.html#method.create_texture_from_hal) 登记 `RESOURCE` 状态和有效内容，检查图集代次并分配图块。GPUI 绘制时只接收已完成的图块。

**交付顺序**　[渲染线程](../crates/tiny-playback/src/video_presenter.rs) 在有空槽且首个获取仍未完成时，可以再处理一帧。最多保留两帧等待交付，复用现有三槽池。没有新任务时，线程通过条件变量间隔约 1 ms 检查队首，新任务、跳转和退出可以提前唤醒。完成结果按提交顺序逐个通知播放器，只有交给应用的有效帧才更新展示时间戳。交付纹理后先让页面替换旧引用，再处理积压的视频请求。

**取消与失败**　首次导入期间保留原始输入和输出槽位。跳转取消待交付帧，已提交的 GPU 工作继续执行，队列完成回调再销毁原始图像并释放信号量和导出引用。获取提交超过 5 秒仍未完成或导入出错时，[交付逻辑](../crates/tiny-playback/src/video_presenter/completion.rs) 使用原输入回退到 BGRA，暂停时也能得到这一帧。

**命令提交**　原生 HAL 屏障与 GPUI 绘制分别使用独立的命令缓冲。获取时先在窗口队列登记等待，再提交获取屏障。归还时先提交释放屏障，再登记信号并提交空批次。这样，即使其他窗口抢先消费[下一次提交的信号量](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Queue.html#method.add_wait_semaphore)，等待仍位于获取之前，通知仍位于释放之后。槽位复用时由 GPU 等待时间线，无需轮询。

## 实现与故障处理

- [播放引擎](../crates/tiny-playback/src/libplacebo/output.rs) 保留 FFmpeg 与 libplacebo 设备关系，使用现有颜色和 Dolby Vision 处理。输出描述符只在首次导入时交给[窗口适配器](../src/player/image_resources/dmabuf.rs)。原有 `render_if_needed` 仍交付 CPU 图像。
- [GPUI 分支](../vendor/README.md) 在 wgpu 图集中登记独立纹理，复用 `PolychromeSprite` 的缩放、裁剪和混合。外部图像不读取 CPU 字节，不进入普通图像上传和两帧延迟回收流程。场景缓存回放会复制帧引用。
- [设备适配](../vendor/gpui_renderer_wgpu/src/wgpu_atlas/dmabuf.rs) 检查 GPU 与驱动 UUID、单平面 modifier、线性采样和时间线 FD 导入。首次失败会记录原因并将同一输入重新渲染为 CPU BGRA。相同设备代次不再反复尝试。设置 `TINY_PLAYER_DMABUF=0` 后重新启动可以强制使用兼容输出。该开关独立于 `TINY_HWDEC`。
- **暂停与跳转**　当前可见图像和每个场景各自持有引用。最后一个引用释放后，渲染线程才能取得独占权并提交释放屏障。未展示的旧帧也已提交获取，所以无需等窗口绘制。三槽都在用时仅该帧走兼容路径。
- **缩放与退出**　更换尺寸或设备时旧池退役，原设备引用随导出纹理保留到最后一次 GPU 使用结束。窗口丢失设备时拒绝旧图块。解码 surface 和输出槽位分别回收，输入侧只对仍在使用的纹理调用 `pl_tex_poll`。
- **观测**　播放信息的 `Display → Video Path` 显示最近一次完成渲染的输入和输出。直通示例为 `DRM PRIME → DMA-BUF`、`Vulkan → DMA-BUF`。软件解码和显式 VA-API 回传仍有 CPU 输入。`Rendered` 统计当前 presenter 产出的 GPU 帧、首次导入次数、CPU 帧及字节数，包含未上屏就被丢弃的结果，不计字幕、封面或驱动内部传输。

## 验证

### 全屏四组对照

在 Linux 图形会话中选一段至少 8 秒的本地 HDR10 或 Dolby Vision Profile 5 视频。下面的测试打开实际 GPUI 播放页，使用 VA-API 映射和 DMA-BUF 输出，关闭音量并用本地测试接口代替服务器上报。显示至少 8 帧后调用双击对应的全屏切换函数，预热 1 秒，再测量 5 秒。各组独立启动进程。

```sh
export TINY_TEST_RENDER_VIDEO=/path/to/hdr-video.mp4
for redraw in 0 1; do
  for peak in 0 1; do
    TINY_HWDEC=vaapi-vulkan TINY_PLAYER_DMABUF_ASYNC=0 TINY_PLAYER_ON_DEMAND="$redraw" TINY_PLAYER_DELAYED_PEAK="$peak" \
      cargo test --locked --release --lib profile_fullscreen_video_page -- --ignored --nocapture
  done
done
```

在 `FULLSCREEN` 行核对四组 `size`、`scale` 和输入输出路径一致。`switch_drops` 是切换至开始测量期间的输出丢帧增量，`drops` 是后续 5 秒的增量。`fps` 统计页面使用的新视频帧，`redraw_hz` 包含重复画面。测试要求有 DMA-BUF 输出且 `bgra_bytes=0`，不对硬件性能设固定阈值。结合[开关说明](playback-engine.md#按需重绘与-hdr-峰值检测)和阶段计时判断是否存在额外等待。

### 首次导入对照

默认开启异步首次导入。设为 `TINY_PLAYER_DMABUF_ASYNC=0` 后重新启动，仍使用 DMA-BUF，首次获取恢复同步等待。保持片源、窗口和 HDR 设置相同，交替运行两种模式。

```sh
export TINY_TEST_RENDER_VIDEO=/path/to/hdr-video.mp4
for mode in 0 1 0 1 0 1; do
  TINY_HWDEC=vaapi-vulkan TINY_PLAYER_DMABUF_ASYNC="$mode" \
    cargo test --locked --release --lib profile_fullscreen_video_page -- --ignored --nocapture
done
```

核对全屏尺寸下 `slot_new_ms` 非零的单帧日志，分别比较 `output_import_ms`、`output_import_pending_ms`、`pl_render_image_ms` 和 `render_total_ms`。结合 `FULLSCREEN` 的丢帧增量确认收益，并检查 `bgra_bytes=0`。单次提交的 GPU 工作仍需完成，低导入耗时本身不能说明画面已交付。

### 全屏实测记录

#### 首次导入同步与异步

Linux 发布构建使用同一段本地合成的 Dolby Vision Profile 5 动态测试图，3840 × 2160、23.976 fps、37.1 Mbps。按需重绘和延迟峰值检测均开启。按上面的命令交替运行六次，每次从 1280 × 720 切换到 2560 × 1440，屏幕缩放 150%。每种模式取三次切换中的九个新槽位，表中时间均为每个新槽位首帧的均值。

| 首次导入 | 导入占用线程 ms | 暂停处理 ms | 整帧占用线程 ms | 三次切换丢帧 | 稳态 fps | 稳态丢帧 | BGRA 回读字节 |
| --- | ---: | ---: | ---: | --- | ---: | ---: | ---: |
| 同步 | 62.95 | 0 | 71.74 | 1、2、2 | 23.99 | 0 | 0 |
| 异步 | 0.24 | 60.12 | 36.22 | 0、0、0 | 23.99 | 0 | 0 |

异步模式下，待交付时间可以与处理下一帧重叠。新槽位的 `pl_render_image_ms` 从均值 6.41 ms 增至 33.84 ms，部分等待转移到后续渲染。单帧从开始处理到结果发布仍可能超过 41.71 ms，其他轮次也曾出现切换丢 1 帧。实际效果需结合原片、驱动和负载复测。

#### 按需重绘与延迟峰值检测

异步首次导入改造前，Linux 发布构建对照使用 3840 × 2160、23.976 fps、约 37 Mbps 的 HEVC Main 10 动态测试图，附 Dolby Vision Profile 5 RPU。窗口输出从 1280 × 720 切换至 2560 × 1440，屏幕缩放 150%。四组均走 `DRM PRIME → DMA-BUF`，`bgra_bytes=0`。下表的渲染线程耗时取全屏后四个完整的 30 帧分组均值，排除单独记录的纹理首帧。页面帧率与稳态丢帧使用上述 5 秒窗口。

| 按需重绘 | 延迟峰值 | 页面重绘 Hz | 新视频帧 fps | 渲染线程 ms/帧 | 切换丢帧 | 稳态丢帧 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 关 | 关 | 59.74 | 23.78 | 25.71 | 3 | 0 |
| 开 | 关 | 25.99 | 23.99 | 21.62 | 2 | 0 |
| 关 | 开 | 55.96 | 23.98 | 1.29 | 3 | 0 |
| 开 | 开 | 23.99 | 23.99 | 0.85 | 2 | 0 |

组合模式下，峰值检测与色调映射出现在同一 GPU 阶段，渲染线程减少了同步等待。GPU 仍在异步工作。切屏时三个新槽位的 `output_import_ms` 分别为 60.30、71.72、68.33 ms，均超过约 41.71 ms 的单帧预算。这组数据采用同步首次导入，计时包含获取屏障及之前的 GPU 工作。槽位复用后 `output_acquire_ms` 均值约为 0.03 ms。

这段合成素材在关闭两个开关时也没有出现持续丢帧。原片仍需按相同条件复测，尤其应检查切屏后丢帧计数是否继续增长，以及明暗切换时的亮度变化。

### 离屏与纹理回归

要对比[视频渲染分阶段计时](playback-engine.md#视频渲染分阶段计时)，可用本地生成的 4K HEVC Main 10 HDR10 色条运行离屏测试。GPUI 离屏画布固定为 2560 × 1440，渲染请求依次为 720p、1440p 和 720p，每段取 36 帧。测试期间不逐帧读取截图。可设置 `TINY_TEST_RENDER_VIDEO` 指向本地视频文件，需有足够时长完成三个阶段。结果仅反映离屏播放路径。

```sh
TINY_HWDEC=vaapi-vulkan cargo test --locked --lib profile_video_render_stages -- --ignored --nocapture
```

以下测试会用 FFmpeg 的 libx264、libx265 生成本地片段，需可访问对应的 GPU 和驱动。无界面测试只在校验结果时读回截图。窗口测试会短暂打开一个 320 × 192 的窗口，逐个运行。

```sh
for mode in vaapi-vulkan vulkan off; do
    TINY_HWDEC="$mode" cargo test --locked --lib player::image_resources::dmabuf::tests::dma_buf -- --ignored --test-threads=1
done
TINY_HWDEC=vaapi-vulkan cargo test --locked --lib native_video_window -- --ignored --nocapture
env -u WAYLAND_DISPLAY TINY_HWDEC=vulkan cargo test --locked --lib native_video_window -- --ignored --nocapture
cargo test --locked -p tiny-playback dmabuf_pool_reconfiguration_releases_gpu_resources_and_file_descriptors -- --ignored
```

本机 AMD GPU 上的 Wayland 与 X11 窗口分别使用 VA-API 映射和原生 Vulkan Video。两次各处理 24 帧，均为 3 次导入、0 字节 CPU 视频输出。三种解码方式的离屏测试包含 H.264 连续播放、暂停重绘、跳转、尺寸切换、未绘制帧复用、槽位占满、导入失败与恢复。延迟导入测试拦住两个真实槽位的交付，分别检查按序交付、取消后的槽位回收和异步错误回退。HEVC Main 10 / PQ 色条测试对比 CPU 与外部纹理合成后的整幅截图，8 位通道最大允许误差为 2，同时检查前景覆盖。

这些结果没有测量整机加速比。其他 GPU、混合显卡、设备丢失恢复、长时高分辨率播放和真实字幕片源仍需单独验收。
