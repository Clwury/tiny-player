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

每个尺寸按需分配最多三个槽位。导出格式支持存储图像时，允许计算着色器直接写入最终 BGRA8 纹理。若驱动无法按此用途分配，则重试普通可渲染、可采样的 DMA-BUF。

窗口、切换过渡、全屏原生尺寸和全屏降档尺寸可以复用各自的池，避免切换时销毁信号量导致渲染线程等待 GPU。除当前池外，同一设备代次最多保留三个备用池，按各槽位的 `shared_mem.size` 合计上限为 144 MiB。3840 × 2160、1920 × 1080、1280 × 720 的 BGRA8 各三帧约需 129 MiB，实际还要计入驱动对齐。大小未知或单池超限时不缓存，合计超限时先退役最早移入备用列表的池。当前池、场景引用和驱动开销另计。

| 时机 | 引擎交给展示适配层的内容 | 持有与释放 |
| --- | --- | --- |
| 建池 | 设备标识、池代次、槽位、宽高、格式、modifier、逐行字节数、偏移、内存 FD 和信号量 FD | libplacebo 持有原始输出纹理。交给导入方的是具有明确所有权的 FD |
| 每帧 | 会话代次、池代次、槽位、帧序号或 PTS、可读信号值，以及持有该帧的对象 | 页面引用仍存活时阻止引擎覆盖，逐帧无需发送 FD |
| 退役 | 无需再次向 GPUI 请求归还 | 引擎回收自己的信号量。GPUI 保留导出的纹理引用及其导入的信号量，直到场景和 GPU 读取结束 |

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

**换池回收**　同设备下普通改尺寸、单池超限或备用池淘汰时，引擎立即放下对应的纹理和目标引用，只把生产端信号量移入[回收队列](../crates/tiny-playback/src/libplacebo/output/linux/retirement.rs)。已交给 GPUI 的纹理由场景和队列完成回调继续保活。同设备改尺寸也保留独立的 VA 输入队列。

最后一次成功的 `pl_vulkan_hold_ex` 在所有权屏障之后提交奇数信号，已包含此前的归还等待。引擎用[零超时 vkWaitSemaphores](https://docs.vulkan.org/refpages/latest/refpages/source/vkWaitSemaphores.html)检查这个值，确认生产端提交完成后才[销毁对应信号量](https://docs.vulkan.org/refpages/latest/refpages/source/vkDestroySemaphore.html)。每次准备输出池和空闲轮询时都检查全部待回收项，允许乱序完成。检查后最多保留 6 个信号量，超出时只等最早的超额项。退出或设备更换时等待剩余项。若写入中断、缺少查询入口或 Vulkan 查询报错，仍用 `pl_gpu_finish` 兜底。

**首次导入**　每个新槽位首次使用时，[窗口适配器](../src/player/image_resources/dmabuf.rs) 调用 `begin_import` 导入两个 FD、提交获取屏障，并保存该次提交的 `SubmissionIndex`。渲染线程用零超时查询这次提交。只有 GPU 确认完成后，才用 [create_texture_from_hal](https://docs.rs/wgpu/31.0.1/wgpu/struct.Device.html#method.create_texture_from_hal) 登记 `RESOURCE` 状态和有效内容，检查图集代次并分配图块。GPUI 绘制时只接收已完成的图块。

**交付顺序**　[渲染线程](../crates/tiny-playback/src/video_presenter.rs) 在有空槽且首个获取仍未完成时，可以再处理一帧。最多保留两帧等待交付，复用现有三槽池。没有新任务时，线程通过条件变量间隔约 1 ms 检查队首，新任务、跳转和退出可以提前唤醒。完成结果按提交顺序逐个通知播放器，只有交给应用的有效帧才更新展示时间戳。交付纹理后先让页面替换旧引用，再处理积压的视频请求。

**取消与失败**　首次导入期间保留原始输入和输出槽位。跳转取消待交付帧，已提交的 GPU 工作继续执行，队列完成回调再销毁原始图像并释放信号量和导出引用。获取提交超过 5 秒仍未完成或导入出错时，[交付逻辑](../crates/tiny-playback/src/video_presenter/completion.rs) 使用原输入回退到 BGRA，暂停时也能得到这一帧。

**命令提交**　原生 HAL 屏障与 GPUI 绘制分别使用独立的命令缓冲。获取时先在窗口队列登记等待，再提交获取屏障。归还时先提交释放屏障，再登记信号并提交空批次。这样，即使其他窗口抢先消费[下一次提交的信号量](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Queue.html#method.add_wait_semaphore)，等待仍位于获取之前，通知仍位于释放之后。槽位复用时由 GPU 等待时间线，无需轮询。

## 实现与故障处理

- [播放引擎](../crates/tiny-playback/src/libplacebo/output.rs) 保留 FFmpeg 与 libplacebo 设备关系，使用现有颜色和 Dolby Vision 处理。输出描述符只在首次导入时交给[窗口适配器](../src/player/image_resources/dmabuf.rs)。原有 `render_if_needed` 仍交付 CPU 图像。
- [GPUI 分支](../vendor/README.md) 在 wgpu 图集中登记独立纹理，复用 `PolychromeSprite` 的缩放、裁剪和混合。外部图像不读取 CPU 字节，不进入普通图像上传和两帧延迟回收流程。场景缓存回放会复制帧引用。
- [设备适配](../vendor/gpui_renderer_wgpu/src/wgpu_atlas/dmabuf.rs) 检查 GPU 与驱动 UUID、单平面 modifier、线性采样和时间线 FD 导入。首次失败会记录原因并将同一输入重新渲染为 CPU BGRA。相同设备代次不再反复尝试。设置 `TINY_PLAYER_DMABUF=0` 后重新启动可以强制使用兼容输出。该开关独立于 `TINY_HWDEC`。
- **暂停与跳转**　当前可见图像和每个场景各自持有引用。最后一个引用释放后，渲染线程才能取得独占权并提交释放屏障。未展示的旧帧也已提交获取，所以无需等窗口绘制。三槽都在用时仅该帧走兼容路径。
- **缩放与退出**　普通缩放、设备变更和输出失效会清理旧池。全屏切换时仅复用同设备代次、同尺寸的备用池，仍需等所有场景释放引用才能写入。窗口丢失设备时拒绝旧图块。解码 surface 和输出槽位分别回收。[输入侧](../crates/tiny-playback/src/libplacebo/dmabuf.rs)在提交输出信号后非阻塞检查旧输入。最多保留两帧，包含当前提交。正常播放期间只有队列已满且两帧仍忙时，才等待最早一帧。
- **观测**　播放信息的 `Display → Video Path` 显示最近一次完成渲染的输入和输出。直通示例为 `DRM PRIME → DMA-BUF`、`Vulkan → DMA-BUF`。软件解码和显式 VA-API 回传仍有 CPU 输入。`Rendered` 统计当前 presenter 产出的 GPU 帧、首次导入次数、CPU 帧及字节数，包含未上屏就被丢弃的结果，不计字幕、封面或驱动内部传输。

## 全屏切换

双击、全屏快捷键和 Esc 使用同一条切换路径。播放中的 DMA-BUF 视频按以下顺序过渡。

1. 进入全屏时记录窗口纹理尺寸，前 300 ms 按窗口宽高比提交过渡画面。若超过 1280 × 720 的像素量，按比例缩小到这一预算附近。窗口已经显示全部片源像素时沿用现有纹理尺寸。GPUI 立即按新视口绘制视频、字幕和控件。
2. 过渡结束后，按视频实际覆盖的设备像素请求纹理，宽高不超过片源。150% 缩放下，3840 × 2160 视频占满 2560 × 1440 的逻辑视口时，原生目标是 3840 × 2160。
3. 退出时用此前的窗口尺寸计算同一过渡尺寸，没有记录时以当前纹理为准。300 ms 后按实际窗口校准。暂停、清除画面和源尺寸变化会取消过渡。

设置 `TINY_PLAYER_DMABUF_TRANSITION=0` 并重启可关闭尺寸过渡和相应的备用池复用。全屏稳定后的缩放策略、异步首次导入及[输出队列的截止时间判断](playback-engine.md#输出丢帧)独立运行。

### 全屏自适应缩放

Linux 播放页在切换和全屏播放时向引擎提供提示。[缩放控制器](../crates/tiny-playback/src/libplacebo/scaling.rs)优先调整采样滤镜，只有 `auto` 允许在持续过载时降低全屏纹理尺寸。三个档位共用主图放大滤镜、[Dolby Vision 场景亮度和 HDR 峰值策略](playback-engine.md#按需重绘与-hdr-峰值检测)及色调映射。窗口稳定后、暂停时收到的新帧、BGRA 回退和 Windows D3D11 输出均使用默认滤镜。

| `TINY_PLAYER_DMABUF_SCALING` | 色度放大 | 主图缩小 |
| --- | --- | --- |
| `auto`（默认） | 过渡和全屏起始阶段用性能档，随后按帧预算逐级调整 | 随档位变化 |
| `native` | 与自动模式相同，过渡结束后锁定原生目标尺寸 | 随档位变化 |
| `performance` | 双线性 | 硬件直接采样，跳过额外抗混叠 |
| `balanced` | 双线性 | libplacebo 默认滤镜 |
| `quality` | libplacebo 默认滤镜 | libplacebo 默认滤镜 |
| `legacy` | 仅在 300 ms 过渡期间使用双线性 | libplacebo 默认滤镜 |

性能档可能让细密条纹出现混叠，双线性色度放大可能让彩色边缘变软。只改变滤镜时无需重新分配纹理。上述环境变量在进程启动后首次使用时读取。设置 `TINY_PLAYER_DMABUF_SCALING=native` 可保留自适应滤镜并禁止过载降分辨率。固定档位和 `legacy` 同样保留目标尺寸。若还要跳过 300 ms 过渡，可同时设置 `TINY_PLAYER_DMABUF_TRANSITION=0`。

自动模式使用按播放倍速换算的原始帧时长作为预算。渲染线程工作耗时和 GPU 各阶段最近可用样本的总和分别计算占比。GPU 占比按新样本权重 20% 平滑，异步样本可能来自较早的帧。调档无需开启调试日志，也不会为获取时间戳等待 GPU。

- 性能档连续积累至少 800 ms 的帧预算，且两项占比均低于 67%，升至均衡档。均衡档连续积累至少 2 秒，且两项均低于 50%，恢复默认滤镜。缺少完整 GPU 样本时不升档。
- 异步回收时，即使线程很快完成提交，旧输入仍可能被 GPU 占用。若本次提交后旧输入仍忙、当帧有完整 GPU 样本且平滑占比达到 80%，控制器将本帧计为高负载。单独一次输入忙碌不会触发降档。
- 连续两帧出现线程耗时达到预算、GPU 平滑占比达到 95% 或上述高负载，或检测到新增输出丢帧时，降低一档。之后需要至少 5 秒的连续余量才能再次升档。
- `auto` 仅对像素量大于 3200 × 1800 的原生目标评估降分辨率。性能档下，线程耗时或当次 GPU 样本达到预算、或旧输入和 GPU 样本共同表明高负载时，累加一帧预算，否则扣减一帧，每次最多 50 ms。累计达到 333 ms 后调低一级，换档后重新计量。以 4K 为例，纹理依次为 3840 × 2160、3200 × 1800、2560 × 1440 和 1920 × 1080。各级直接从原生目标计算，GPUI 的显示区域保持不变。
- 出现新增输出丢帧、当帧有 GPU 样本且平滑 GPU 耗时达到帧预算时，降档门槛缩短到 125 ms。若按像素量估算下一级仍将占用超过 80% 的预算，可跳过一个中间尺寸。单次尖峰或仅有丢帧计数变化均不足以降分辨率。
- 恢复时按下一级的像素量预留 20% 余量。线程和 GPU 占比都连续至少 5 秒低于对应阈值才升一级，1080p 回到 1440p 的阈值为 45%，1440p 回到 1800p 为 51.2%，1800p 回到 2160p 约为 55.6%。恢复原生尺寸后再评估滤镜升档。
- 播放代次、源尺寸、目标尺寸或输出设备变化时重新评估负载。日志中的 `DMA-BUF fullscreen scaling changed` 记录滤镜变化，`DMA-BUF fullscreen resolution changed` 记录目标、变化前后尺寸、平滑 GPU 占比、是否有新增丢帧和累计超预算时间。

## 验证

### 缩放策略对照

选用至少 15 秒的同一段本地视频，保持显示缩放、解码模式和其他渲染设置一致。下面的测试交替运行自动和原生模式，各测两次。每次先在窗口内播放约 2 秒，记录进入全屏首秒的页面新帧数和输出丢帧，随后测 9 秒稳态播放。对照 `FULLSCREEN` 的 `target`（设备像素目标）和 `size`（页面当前纹理）。原生模式会检查两者一致。

```sh
export TINY_TEST_RENDER_VIDEO=/path/to/video-with-audio.mp4
for mode in auto native auto native; do
  TINY_PLAYER_DMABUF_SCALING="$mode" TINY_TEST_FULLSCREEN_SECONDS=9 TINY_HWDEC=vaapi-vulkan \
    cargo test --locked --release --lib profile_fullscreen_video_page -- --ignored --nocapture
done
```

### 连续全屏切换

选择带音轨的本地视频，以便覆盖音频时钟驱动的输出调度。五轮测试建议片长至少 24 秒。每轮窗口播放约 2 秒，进入全屏后记录首秒增量，再退出全屏。最后一轮保留全屏，默认再测 5 秒稳态播放。设置 `TINY_TEST_FULLSCREEN_WARMUP_MS=0` 可在页面采用至少 8 帧后尽早发起第一次切换，后续各轮仍在窗口内等待约 2 秒。

```sh
TINY_TEST_RENDER_VIDEO=/path/to/video-with-audio.mp4 TINY_TEST_FULLSCREEN_SWITCHES=5 \
  TINY_HWDEC=vaapi-vulkan cargo test --locked --release --lib profile_fullscreen_video_page -- --ignored --nocapture
```

先用 `STARTUP` 的 `drops` 记录首次切换前的累计值，再对照每轮 `TRANSITION` 的 `size`、`new_frames`、`switch_drops` 和累计 `dma_buf_imports`。`WINDOWED` 的 `exit_drops` 统计退出全屏至下一次进入前的增量。`FULLSCREEN` 中的 `transition_drops` 是所有进入全屏首秒的合计，`switch_drops` 只对应最后一轮，`drops` 只对应稳态区间。新帧数按 GPUI 页面采用的新图像统计，显示器扫描输出需另行测量。

### 全屏四组对照

在 Linux 图形会话中选一段至少 10 秒的本地 HDR10 或 Dolby Vision Profile 5 视频。下面的测试打开实际 GPUI 播放页，使用 VA-API 映射和 DMA-BUF 输出，关闭音量并用本地测试接口代替服务器上报。窗口播放至少 2 秒且显示至少 8 帧后调用双击对应的全屏切换函数，预热 1 秒，再测量 5 秒。各组独立启动进程。

```sh
export TINY_TEST_RENDER_VIDEO=/path/to/hdr-video.mp4
for redraw in 0 1; do
  for peak in 0 1; do
    TINY_HWDEC=vaapi-vulkan TINY_PLAYER_DMABUF_SCALING=quality TINY_PLAYER_DMABUF_ASYNC=0 TINY_PLAYER_ON_DEMAND="$redraw" TINY_PLAYER_DELAYED_PEAK="$peak" \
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
  TINY_HWDEC=vaapi-vulkan TINY_PLAYER_DMABUF_SCALING=quality TINY_PLAYER_DMABUF_ASYNC="$mode" \
    cargo test --locked --release --lib profile_fullscreen_video_page -- --ignored --nocapture
done
```

核对全屏尺寸下 `slot_new_ms` 非零的单帧日志，分别比较 `output_import_ms`、`output_import_pending_ms`、`pl_render_image_ms` 和 `render_total_ms`。结合 `FULLSCREEN` 的丢帧增量确认收益，并检查 `bgra_bytes=0`。单次提交的 GPU 工作仍需完成，低导入耗时本身不能说明画面已交付。

### 全屏实测记录

#### Dolby Vision 全屏持续丢帧

2026 年 12 月 17 日的原片日志记录了两次全屏播放。片源为 3840 × 2160、约 23.976 fps 的 Dolby Vision Profile 5，单帧预算约 41.71 ms。140 条 `VO skipped expired frames before rendering` 事件的 `expired` 合计 144 帧。按尺寸分组日志的时间边界估算，4K 起始段约 8 帧，降到 3200 × 1800 后约 136 帧。分组在下一次尺寸变化时才落盘，因此各段归属可能相差少量帧。

| 3200 × 1800 阶段 | 第一次全屏 | 第二次全屏 |
| --- | ---: | ---: |
| 渲染帧数及时间跨度 | 512 帧 / 25.77 秒 | 122 帧 / 6.17 秒 |
| 渲染吞吐量 | 19.9 fps | 19.8 fps |
| GPU 时间样本中位数 | 47.95 ms | 47.79 ms |
| 渲染线程每帧平均耗时 | 42.80 ms | 45.23 ms |
| 其中 `pl_render_image_ms` | 42.44 ms | 44.34 ms |

这段时间 42 个 GPU 样本中有 32 个超过预算。日志将颜色解码、重塑、峰值检测、色调及色域映射和抖动记作一次 GPU 调度，无法仅凭该日志拆分各项开销。两段合计 634 帧，首次导入摊到每帧约 0.003 ms，`bgra_ms=0`。第二次降档有一帧 `pool_prepare_ms=64.30`，会增加切换等待。全屏持续过期主要发生在颜色处理吞吐低于片源帧率、旧控制器已用尽唯一一次降档之后。

[mpv 0.42 的 VO](https://github.com/mpv-player/mpv/blob/b0841e8c4d156b8403dc1876c4cbd9011eb583f3/video/out/vo.c#L950-L969)同样会在渲染前检查显示结束时间并保护长时间没有画面的情况。本项目保留截止时间、队列容量和丢帧计数。参考 mpv 的 [Dolby Vision 元数据映射](https://github.com/mpv-player/mpv/blob/b0841e8c4d156b8403dc1876c4cbd9011eb583f3/video/mp_image.c#L1209-L1224)，补齐 Level 1 场景亮度。引擎随后在数据有效时跳过冗余检测，持续超预算时由本项目的控制器继续调整纹理尺寸。原片旧日志未记录 Level 1，需在新日志中核对 `dovi_level1`。

以下为 Linux Wayland、AMD GPU、150% 缩放下的发布构建复测，使用本地 4K HEVC Main 10 合成片和 AAC 音轨。各组都走 `DRM PRIME → DMA-BUF`，`bgra_bytes=0`。表中首秒丢帧从进入全屏开始计数，稳态从首秒结束后开始计数。

| 合成片场景 | 最终纹理 | 首秒丢帧 | 稳态区间 | 页面帧率 | 稳态丢帧 |
| --- | --- | ---: | ---: | ---: | ---: |
| 23.976 fps，有效 Level 1 | 3840 × 2160 | 0 | 16 秒 | 23.99 | 0 |
| 同片，`TINY_PLAYER_DOVI_LEVEL1=0` | 3840 × 2160 | 0 | 16 秒 | 23.92 | 0 |
| 23.976 fps，轮换两组 Level 1 和缺失数据 | 3840 × 2160 | 0 | 18 秒 | 24.04 | 0 |
| 36 fps，移除 Level 1 的压力片 | 2560 × 1440 | 3 | 13 秒 | 36.06 | 0 |

同片开关 Level 1 时，4K GPU 时间样本中位数分别为 30.6 和 34.5 ms。另用有效 Level 1 片连续进入全屏 5 次、退出 4 次，进入、退出和最后 9 秒均无新增输出丢帧。压力片在旧实现中停在 3200 × 1800，后续 13 秒为 31.83 fps，输出丢帧增量也为 0。因此需要同时检查新帧率和计数。合成片的场景亮度仅用于验证处理路径。

#### DMA-BUF 输入纹理异步回收

启用 Level 1 后、改造输入回收前的原片复测共渲染 1,140 帧，全部为 `dovi_level1=true` 和 `DRM PRIME → DMA-BUF`。7 次进入全屏，3 次从 4K 降至 3200 × 1800。第三次降档前最后 7 帧的渲染线程平均耗时为 43.14 ms，其中 `pl_tex_poll_wait_ms` 为 42.64 ms。降档后前三帧仍分别耗时 40.59、32.18 和 32.52 ms 轮询旧输入，随后记录到唯一一次 VO 过期跳帧。此次片段和前述 144 帧过期的片段不同，且日志缺少页面新帧率和完整 VO 计数。

为复现并对照，使用同一段合成 4K HEVC Main 10、Profile 5、有效 Level 1 和 AAC 音轨，在 Linux Wayland、AMD GPU、150% 缩放下以 30 fps 播放。每版运行 3 次，进入全屏首秒后再测 9 秒。两版最终纹理均为 3200 × 1800，`bgra_bytes=0`。耗时按降档前的 4K 渲染帧数加权，表示线程占用时间。降档时机和帧数不同，无法从中推算 GPU 加速比。

| 30 fps 全屏对照 | 同步回收上一帧 | 两帧异步回收并反馈负载 |
| --- | ---: | ---: |
| 4K 渲染帧数合计 | 73 | 50 |
| 4K 每帧输入轮询耗时 | 21.98 ms | 0.005 ms |
| 4K 每帧渲染线程耗时 | 22.47 ms | 0.52 ms |
| 进入全屏前累计丢帧 | 4、0、1 | 1、1、1 |
| 进入全屏首秒丢帧 | 0、0、0 | 0、0、0 |
| 进入全屏首秒页面新帧数 | 26、27、27 | 24、24、26 |
| 后续 9 秒页面帧率 | 29.98、29.99、29.98 | 30.10、29.99、29.98 |
| 后续 9 秒丢帧 | 1、1、1 | 0、0、0 |

仅异步回收时，三轮 30 fps 测试均停在 4K，VO 未记录全屏丢帧，页面却只采用了 21.77～24.32 fps。加入旧输入忙碌和 GPU 占比的联合判断后，上表 50 帧中有 41 次提交时仍有旧输入忙碌，均未触发队列满等待。自动模式恢复降档，稳态页面帧率回到片源帧率附近。首秒仍有页面合并更新，VO 计数无法覆盖这一现象。

最终构建用 23.976 fps 合成片连续进入全屏 5 次、退出 4 次，原生 4K 稳态 9 秒为 23.99 fps，启动、切换及稳态均无输出丢帧。30 fps 连续进入 4 次、退出 3 次，启动丢 1 帧，切换和稳态无新增丢帧。开发中另一次 30 fps 连续切换曾在新槽位首次导入待交付约 67 ms 时出现 1 帧过期。原片仍需用[完整渲染日志](playback-engine.md#视频渲染分阶段计时)复测异步回收效果。

#### 早期设备像素目标与单次降档对照

Linux Wayland、AMD GPU、150% 桌面缩放，发布构建播放 3840 × 2160、23.976 fps 的本地 HEVC 合成测试图，带 48 kHz AAC 音轨。窗口纹理为 1920 × 1080，过渡为 1280 × 720，全屏原生目标为 3840 × 2160。每次先记录进入全屏的首秒，再测 9 秒。Dolby Vision Profile 5 测试片约 42.2 Mbps，按 `auto`、`native` 交替运行两轮。各组均为 `DRM PRIME → DMA-BUF`，`bgra_bytes=0`。

| 片源与模式 | 最终纹理 | 进入首秒输出丢帧 | 后续 9 秒页面帧率 | 后续 9 秒输出丢帧 |
| --- | --- | ---: | ---: | ---: |
| SDR · `auto` | 3840 × 2160 | 0 | 23.99 | 0 |
| Dolby Vision · `auto` | 3200 × 1800 | 1、2 | 24.10、23.99 | 0、0 |
| Dolby Vision · `native` | 3840 × 2160 | 0、0 | 22.21、22.10 | 4、4 |

本机 Dolby Vision 原生尺寸的 GPU 耗时样本中位数约为 44–45 ms，高于每帧 41.71 ms 的预算。自动模式在性能档持续过载后降到 3200 × 1800，GPU 样本中位数降到约 31–34 ms。两次降档首帧的 `pool_prepare_ms` 均低于 0.003 ms。短时间采样的页面帧率会受统计边界影响。

另一次自动模式连续切换测试中，5 次进入全屏首秒共丢 2 帧，4 次退出共丢 1 帧，最后 5 秒为 23.79 fps、丢 2 帧。累计导入 30 次，备用池总量受限时部分尺寸需要重新导入。以上为合成片在本机的测量，实际影片的 GPU 负载和丢帧情况会有差异。

### 全屏历史对照

以下各组数据采集于改用设备像素之前。当时 150% 缩放下的全屏目标采用了 2560 × 1440 逻辑尺寸。

#### 自适应缩放与截止时间选帧

Linux Wayland、AMD GPU、150% 桌面缩放，发布构建从 1280 × 720 切到 2560 × 1440。片源为 3840 × 2160、23.976 fps 的 Dolby Vision Profile 5 动态合成片，带 48 kHz AAC 音轨。两组均走 `DRM PRIME → DMA-BUF`，开启按需重绘、延迟峰值检测、异步首次导入、尺寸过渡和截止时间选帧。对照只改变缩放滤镜策略。以下每列按该模式两次运行的顺序列出。

| 指标 | `legacy` | `auto` |
| --- | ---: | ---: |
| 切换前累计输出丢帧 | 0、0 | 0、0 |
| 首秒页面新帧数 | 18、18 | 21、23 |
| 首秒输出丢帧增量 | 3、3 | 0、0 |
| 后续 9 秒页面帧率 | 22.10、21.99 fps | 23.99、24.10 fps |
| 后续 9 秒输出丢帧增量 | 2、2 | 0、0 |
| CPU 视频回读字节 | 0、0 | 0、0 |

两次 `legacy` 运行分别在提交 GPU 前跳过 5 帧已过期画面，都已计入表中。两次 `auto` 运行均从性能档升至均衡档。按页面采用图像的次数计算短时帧率，计数边界可能让测得值略高于片源帧率。该对照无法单独量化截止时间选帧的收益。

同一构建另跑三组自动模式，每组 5 次进入、4 次退出。15 次进入与 12 次退出都没有新增输出丢帧。每次进入首秒页面平均采用 22.53 帧，每组累计导入 5、6、5 次，最后 5 秒分别为 24.19、23.99、23.99 fps。两次快速切换测试分别在页面采用 8 帧和 9 帧后进入全屏，首秒均交付 23 帧。上述自动模式测试的启动、稳态输出丢帧与视频回读字节均为零。实际片源仍需关注画面细节、明暗变化和长时间播放表现。

#### 早期尺寸过渡与背压对照

原片日志中，3840 × 2160、23.976 fps 的 Dolby Vision Profile 5 视频有 7 次切换到 2560 × 1440。每次切换后的时间戳跨度都比实际渲染帧数多出约两帧。原日志没有逐次输出丢帧事件，这里用时间戳定位异常区间。

21 个新槽位的首次导入平均占用线程 0.26 ms。异步待交付时间平均 88.48 ms，可与后续工作重叠。旧池退役等准备工作最长 59.40 ms。第二、第三个新槽位的 `pl_render_image_ms` 均值分别为 69.73 和 92.37 ms，超过 41.71 ms 的单帧预算。带音轨复测时，能看到渲染跟不上导致三帧队列满，以及单次慢帧触发提前丢弃两种情况。仅降低导入调用耗时无法解决这两类问题。

Linux 发布构建使用带 48 kHz AAC 音轨的 4K、23.976 fps Dolby Vision Profile 5 合成视频。按 150% 桌面缩放从 1280 × 720 切到 2560 × 1440，走 `DRM PRIME → DMA-BUF`。基线保留改造前的渲染与丢帧策略，增加相同的切屏采样。两版交替各运行三组，每组进入全屏五次。两版均开启按需重绘、延迟峰值检测和异步首次导入。

| 指标 | 改造前 | 改造后 |
| --- | ---: | ---: |
| 每组进入全屏首秒输出丢帧合计 | 9、10、10 | 0、0、0 |
| 每次进入全屏首秒页面平均新帧数 | 20.13 | 23.13 |
| 每组累计导入次数，含初始窗口 | 30 | 6 |
| 全屏新槽位首帧平均 `pl_render_image_ms` | 63.57 | 25.67 |
| 三组稳态合计输出丢帧 | 0 | 0 |
| CPU 视频回读字节 | 0 | 0 |

改造后三组稳态帧率为 23.79、24.18、23.99 fps。12 次退出全屏中有两次各丢 3 帧，均在第 3 次退出附近。另试过在退出时立即切回小尺寸，退出丢帧总数降到 3 帧，但进入全屏又丢了 4 帧，当时保留了双向过渡。当前版本在退出时立即请求此前的窗口尺寸，并同时调整滤镜。合成视频结果不能保证原片和其他 GPU 上的表现。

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
