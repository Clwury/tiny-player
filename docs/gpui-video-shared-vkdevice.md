# 方案 B · GPUI 与 libplacebo 共享 VkDevice

[方案对比与实测](gpui-video-comparison.md) · [方案 A · GPUI Fork + DMA-BUF](gpui-video-dmabuf.md)

**适用场景**　Linux 上以 VA-API 为主要解码路径，应用能够控制 GPUI 的 Vulkan 设备创建与提交。离屏原型已经验证同一个 `VkDevice`、`VkQueue` 和输出 `VkImage` 的读写交接。真实窗口及 FFmpeg 原生 Vulkan Video 共用设备仍需实现和验证。

## 谁持有设备

建议由 GPUI 的 wgpu 上下文持有设备。应用可以在没有播放会话时打开窗口，切集和停止播放只释放该会话的渲染资源。libplacebo 借用设备，把颜色转换结果直接写入 GPUI 分配的纹理。

```mermaid
flowchart TB
    subgraph device["GPUI / wgpu 持有的 VkDevice"]
        owner["GPUI 图形上下文"] -->|pl_vulkan_import| pl["libplacebo"]
        owner -->|分配| pool["BGRA8 纹理池 · 三个 VkImage"]
        pl -->|pl_vulkan_wrap 后写入| pool
        pool -->|直接采样| scene["GPUI 视频、字幕和控件合成"]
    end
    va["VA-API · NV12 / P010"] -->|DMA-BUF| pl
    scene --> window["窗口"]
```

共享的是 **libplacebo 到 GPUI 的输出**。VA-API 仍通过 DRM PRIME 导出解码表面。软件 YUV 仍需上传。视频转换、写入目标纹理和 GPUI 合成也仍然消耗 GPU 带宽。

离屏对照中，本机 AMD 核显的每帧耗时中位数为 1080p **7.12 ms**、4K **24.31 ms**。实测输入为 NV12，窗口和 P010 是待验证的接入目标。

## 设备创建必须提前协商

当前项目锁定 [GPUI 及 wgpu 版本](../Cargo.lock)，Linux 打包固定了 [libplacebo 提交](../packaging/linux/build-native.sh#L23)。本次使用 GPUI 0.3.0、wgpu 31.0.1、libplacebo 7.365.0。共享设备仍需修改 GPUI 的 Vulkan 后端和窗口绘制入口。

| 阶段 | 实施要点 |
| --- | --- |
| 选择适配器 | 确认当前窗口使用 Vulkan。检查图形队列、输出格式的采样和颜色附件能力。VA-API 的 DRM render node 应匹配该物理设备 |
| 检查特性 | libplacebo 要求设备实际启用 `hostQueryReset` 和 `timelineSemaphore`。本机默认 wgpu 已启用后者，需额外启用前者。原型还选择了 Vulkan 1.3 与 `synchronization2` |
| 创建逻辑设备 | 在 `gpui_renderer_wgpu/src/wgpu_context.rs` 通过 Vulkan HAL 的 `open_with_callback` 补充特性，再调用 [create_device_from_hal](https://docs.rs/wgpu/31.0.1/wgpu/struct.Adapter.html#method.create_device_from_hal)。保留 wgpu 和窗口要求的扩展、特性与队列配置 |
| 借用设备 | 向 `pl_vulkan_import` 传递实例、物理设备、设备、函数入口、实际启用的扩展和特性、可用的队列族与创建标志。仅声明已创建并允许 libplacebo 使用的队列 |
| 导入 VA-API 帧 | 确认外部内存 FD、DMA-BUF、DRM modifier 能力和实际 NV12/P010 平面布局。输出端无需导出显存或信号量 FD |

在设备创建处保留所需信息的自有副本，不能把临时 `pNext` 链的指针留给后台线程。原型按固定版本的 wgpu 配置重建特性链，生产实现应记录最终创建参数，防止升级后出现偏差。物理设备支持的特性可能多于逻辑设备实际启用的特性。

相关约束见 [libplacebo 的设备特性检查](https://github.com/haasn/libplacebo/blob/8c5b8d2fe001336f807a662394d90af396755f20/src/vulkan/context.c#L332-L363) 和 [Vulkan 互操作接口](https://github.com/haasn/libplacebo/blob/8c5b8d2fe001336f807a662394d90af396755f20/src/include/libplacebo/vulkan.h#L388-L620)。如果当前 GPUI 设备已创建且缺少必要特性，当前会话应使用兼容输出。

## 输出纹理和状态交接

在 `wgpu_atlas.rs` 分配独立纹理，复用现有 `PolychromeSprite` 的采样与合成管线。原型只修改纹理分配与注册，无需改动着色器。普通图像继续使用原有缓存和上传路径。

- **格式**　原型使用 `Bgra8Unorm` 和 `TEXTURE_BINDING | RENDER_ATTACHMENT`，对应 `VK_FORMAT_B8G8R8A8_UNORM`。保持 [引擎输出色彩约定](../crates/tiny-playback/src/libplacebo/color.rs#L89)，避免重复 sRGB 转换或红蓝通道互换。
- **初始化**　每张纹理先由 wgpu 在 GPU 上清空一次，并用 [transition_resources](https://docs.rs/wgpu/31.0.1/wgpu/struct.CommandEncoder.html#method.transition_resources) 将跟踪状态设为 `RESOURCE`。底层图像交回 wgpu 前恢复相符的着色器只读布局。
- **包装**　用 HAL 取得原始 `VkImage`，按真实尺寸、格式和用途调用 `pl_vulkan_wrap`。同一图像只包装一次，随槽位复用。原型用 `pl_vulkan_unwrap` 核对句柄身份。外层持有强引用，确保原始设备和纹理在借用期间存活。

原型为每个槽位创建一个时间线信号量。下面的计数独立于视频 PTS，示例假设双方使用同一条图形队列，每个视频帧只合成一次。

| 动作 | 信号量 | 输出图像 |
| --- | --- | --- |
| wgpu 完成首次清空和状态转换 | 通知 1 | 归 GPUI 持有，处于着色器只读布局 |
| 引擎调用 `pl_vulkan_release_ex`，再执行 `pl_render_image` | 等待 1 | 控制权交给 libplacebo，开始写入 |
| 引擎调用 `pl_vulkan_hold_ex` | 通知 2 | 恢复 `SHADER_READ_ONLY_OPTIMAL`，交回 GPUI |
| GPUI 提交视频与 UI 合成 | 等待 2，完成后通知 3 | GPU 已完成本轮采样 |
| 槽位无场景引用后再次写入 | 等待 3，依次通知 4、5 | 循环复用 |

同队列族原型使用 `VK_QUEUE_FAMILY_IGNORED`。改用其他队列族前需重新检查图像的共享模式、所有权转移和 libplacebo 对包装图像的要求。

## 单条图形队列如何服务后台线程和窗口

本机 AMD 核显只有一条支持图形的队列。项目的 [tiny-video-render 工作线程](../crates/tiny-playback/src/video_presenter.rs#L266) 与 GPUI 的窗口提交可以并发运行。接入时要分别解决以下问题。

| 风险 | 建议处理 |
| --- | --- |
| 两个线程同时操作相同 `VkQueue` | 首选一个受控提交入口。若保留并发提交，双方对同一条普通队列使用同一把锁，覆盖所有提交和呈现，包括内部提交。当前 [FFmpeg 队列锁](../crates/tiny-playback/src/libplacebo.rs#L336) 只协调接入它的调用方 |
| 等待和通知落到别的提交上 | 把 [HAL 信号量设置](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Queue.html#method.add_wait_semaphore) 与对应提交放在同一受控区间，防止另一窗口或内部提交插入 |
| 同一队列等待尚未排入的后续任务 | 先确认生产者已提交信号，再让消费者提交等待。避免在队列锁内等待 GPU、其他线程或空槽位 |
| 画面暂停后被复用 | GPU 完成采样和最后一个场景放弃引用是两个条件。每次重绘都要记录新的最后使用点，直至当前帧被替换 |

普通队列的主机同步要求见 [vkQueueSubmit](https://docs.vulkan.org/refpages/latest/refpages/source/vkQueueSubmit.html) 和 [vkQueuePresentKHR](https://docs.vulkan.org/refpages/latest/refpages/source/vkQueuePresentKHR.html)。若设备实际使用内部同步队列，仍需保证提交顺序和纹理所有权。离屏原型只在一个主机线程上顺序提交。

## 不同解码路径的接入范围

### VA-API

当前 [VaapiVulkanMapper](../crates/tiny-playback/src/backend/ffmpeg/hw/vaapi/vulkan.rs#L28) 从 VA-API 派生 FFmpeg Vulkan 设备。[预热和呈现](../crates/tiny-playback/src/video_presenter.rs#L547) 依赖该设备的身份。新路径需要把 DRM PRIME 帧导出与 libplacebo 设备选择拆开，按 GPUI 设备代次重建预热和缓存，复用 [DMA-BUF 平面导入](../crates/tiny-playback/src/libplacebo/dmabuf.rs)。

当前输入帧析构时调用 `pl_gpu_finish`，保护 VA surface 和 FD 的生命周期。原型把引用保留至对应槽位的写完成信号到达，再释放源帧。接入时要验证所有引用源帧的 GPU 任务均已结束，并限制在途 surface 数量。

### FFmpeg 原生 Vulkan Video

[现有解码器](../crates/tiny-playback/src/backend/ffmpeg/hw.rs#L96) 自行创建 Vulkan 设备，[现有映射器](../crates/tiny-playback/src/libplacebo/upload.rs#L110) 直接包装其解码图像。同一物理显卡上的另一个逻辑设备不能直接包装这些句柄。

若要三方共享，需在窗口创建设备时协商视频解码扩展、编解码器与 profile、解码队列和格式要求，并让 FFmpeg 通过 [AVVulkanDeviceContext](https://ffmpeg.org/doxygen/trunk/structAVVulkanDeviceContext.html) 接入已有设备。还要核对队列标志、锁回调、帧池和设备销毁责任。本次 GPUI 设备没有启用 Vulkan Video 解码，原型没有验证此路径。

### 软件解码与其他后端

软件 YUV 可沿用上传和 libplacebo 处理逻辑，改为写入共享目标。已经是 CPU BGRA 的帧可继续走原图像路径。GPUI 选用非 Vulkan 后端时关闭该方案，Windows D3D11 采用[独立的 Win32 共享纹理路径](gpui-video-win32.md)。

## 生命周期与验收

1. 在应用渲染适配层提供与 GPUI 类型无关的设备和纹理借用接口。页面只持有不透明帧引用。遵守 [应用与引擎依赖方向](application-ui-boundaries.md)，避免在 `tiny-playback` 引入 GPUI。
2. 池按设备代次、尺寸、格式区分。暂停重绘、缩放、跳转、被丢弃的帧和多窗口应分别测试。旧帧不可覆盖新场景，也不能留下永远不会触发的信号量等待。
3. 正常关闭时停止新任务，释放场景引用，等待在途工作结束，销毁 libplacebo 纹理包装和导入上下文，再释放借用的底层资源。设备丢失时使整代资源失效，取消等待并重新协商。
4. 验证停止播放后窗口仍可绘制，切集后不复用旧设备句柄。真实窗口还需检查字幕遮挡、拖动与全屏、颜色一致性，以及 UI 线程是否因队列锁或 GPU 等待出现长时间阻塞。
