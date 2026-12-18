# Plays 的 GPUI 视频路径与 tiny-player 改造建议

[两种输出方案对比](gpui-video-comparison.md) · [方案 A · DMA-BUF](gpui-video-dmabuf.md) · [方案 B · 共享 VkDevice](gpui-video-shared-vkdevice.md) · [macOS 适配方案与 M1 实测](gpui-video-macos.md)

**Plays 的 Linux 本地播放仍有整帧 CPU 往返。** 它把常见视频的 YUV 转 RGB 放进 GPUI 绘制阶段，减少了传给 GPU 的像素数据量。macOS 的 VideoToolbox 路径可避免显式 CPU 回读，其中部分 HDR 帧还可以直接使用解码器给出的像素缓冲。

本次按本地 [Plays `463c7dfd`](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/README.md#L262-L264) 和 tiny-player `4c101c4` 追踪源码。讨论范围为本地窗口的正常视频播放，不包含截图、录制和投屏。未运行 Plays 或对两款应用做性能对测。

## 已应用到 tiny-player 的设计

Linux 现已接入[双设备 DMA-BUF 输出](gpui-video-dmabuf.md)。`PresentedFrame` 区分 CPU 图像和外部纹理。每次写入有独立的内容引用，暂停重绘复用当前引用。三槽池按尺寸和设备隔离。清空播放队列、丢弃旧帧时在锁外释放原生资源。输入和输出共用防溢出的平面检查。播放信息单列输入、输出、导入次数和 CPU 输出字节数。保留 libplacebo 色彩处理和独立字幕合成。

## 改造前的像素路径

本文区分两个问题。一是硬解后有没有把完整视频帧下载到 CPU 再上传。二是绘制时能否采样原始解码表面，连额外的 GPU 转换目标也省掉。保留同一个对象引用只说明传递该对象时没有复制像素。

| 路径 | 解码到绘制的主要步骤 | 结论 |
| --- | --- | --- |
| Plays Linux 常见硬解 | 硬件帧 → CPU YUV → 逐行整理 → 上传平面纹理 → GPUI 着色器 | 有 CPU 往返 |
| Plays Linux 软件解码 | CPU YUV → 逐行整理，必要时缩放 → 上传平面纹理 → GPUI 着色器 | 仍有 CPU 复制和上传 |
| Plays macOS 满足直用条件的 HDR 硬解 | VideoToolbox → 原始 CVPixelBuffer → Metal 纹理视图 | 直接复用解码缓冲 |
| Plays macOS 其他可用的硬件表面 | VideoToolbox → 像素转换或缩放至新缓冲 → Metal | 正常路径无显式 CPU 下载，有额外目标 |
| tiny-player 改造前的 VA-API 直接映射或原生 Vulkan 直通 | 硬件帧 → libplacebo → CPU BGRA → GPUI 纹理 | 输入端避免回读，输出端仍有 CPU 往返 |

### Linux 的拷贝发生在哪里

1. [硬解候选](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/hwaccel+linux.rs#L7-L12) 包括 VA-API、CUDA 和 VDPAU。Linux 的 [Frames::on_gpu](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/decoder/video+linux.rs#L34-L37) 固定返回 `None`。[Pictures::picture](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/decoder/video.rs#L1742-L1759) 因此调用 [hwaccel::download](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/hwaccel.rs#L161-L193)，通过 `av_hwframe_transfer_data` 把像素复制到软件帧。复用上次的缓冲能减少分配，传输仍会发生。接口语义见 [FFmpeg 硬件帧文档](https://ffmpeg.org/doxygen/trunk/hwcontext_8h.html)。
2. [YuvConverter](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/yuv.rs#L134-L165) 支持 NV12、P010、8/10 位平面 4:2:0 等格式。即使原尺寸、无需翻转，也会[逐行复制有效字节](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/yuv.rs#L221-L235)到独立的 `Vec`。GPUI 的 [YuvFrame](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/yuv_frame.rs#L82-L97) 用 `Arc` 持有这些 CPU 平面，克隆开销很小。
3. [播放视图](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/block/content_view+linux.rs#L22-L45) 调用自定义 [paint_yuv_frame](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/window.rs#L4151-L4181)。Blade [按帧 ID 查缓存](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/platform/blade/blade_yuv.rs#L162-L203)，首次显示时将数据放入上传缓冲，再执行 `copy_buffer_to_texture`。持续显示同一帧可以跳过重复上传。
4. [fs_yuv](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/platform/blade/shaders.wgsl#L1880-L1914) 采样平面，处理色度位置、颜色矩阵、PQ/HLG 和色调映射，直接参与窗口合成。[关闭 GPU 转换](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/decoder/video+linux.rs#L70-L76)、带 alpha 或需要特定 Dolby Vision 重塑的帧可能改走 [CPU BGRA 图像路径](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/decoder/video.rs#L1795-L1813)。

**仓库里的 DMA-BUF 代码有另一套调用关系。** Plays 修改了 [Blade 的 Vulkan 后端](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/blade-graphics/src/vulkan/dma_buf.rs#L74-L156)。视频平面导入的调用位于 [stream-server 的字幕混合实验](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/crates/stream-server/src/vulkan.rs#L1-L16)，其[编译条件](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/crates/stream-server/src/lib.rs#L50-L51) 是 Linux 测试或 `vulkan` feature。该版本的投屏流程也尚未向它交帧。本地窗口走上面的上传流程。

### macOS 何时能直接用原帧

[VideoToolbox 适配器](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/videotoolbox.rs#L502-L515) 从 FFmpeg 的 `AVFrame.data[3]` 取得 `CVPixelBuffer`。[选择目标缓冲时](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/videotoolbox.rs#L661-L682)，只有 `hdr && as_drawn(...)` 直接保留原缓冲引用。[as_drawn](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/videotoolbox.rs#L981-L1000) 要求像素格式、宽高匹配，有 IOSurface 支撑且矩阵为 BT.2020。

其他成功走硬件表面的帧，包括常见 SDR，使用像素传输会话写入另一个缓冲。[Metal 渲染器](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/platform/mac/metal_renderer.rs#L1920-L1953) 再从各平面创建纹理。带 alpha、硬件表面转换失败或双层合成时仍可能回传 CPU。源码能确认应用分支，不能据此断言驱动内部完全没有复制。

## tiny-player 应保留什么

当前 [VA-API 映射器](../crates/tiny-playback/src/backend/ffmpeg/hw/vaapi/vulkan.rs#L88-L100) 直接导出 DRM PRIME，[解码适配层](../crates/tiny-playback/src/backend/ffmpeg/video.rs#L112-L152) 保留帧引用，[libplacebo](../crates/tiny-playback/src/libplacebo/dmabuf.rs#L83-L139) 导入 NV12/P010 平面。原生 Vulkan 路径可[包装解码图像](../crates/tiny-playback/src/libplacebo/upload.rs#L110)。显式 [VA-API 回传](../crates/tiny-playback/src/backend/ffmpeg/hw/vaapi.rs#L72-L78) 是独立路径。

优先消除输出端的 [两处整帧下载](../crates/tiny-playback/src/libplacebo.rs#L184-L271) 和 [GPUI 图集的暂存与上传](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_renderer_wgpu/src/wgpu_atlas.rs#L507-L553)。[render_image](../src/player/image_resources.rs#L10-L16) 已经移动像素分配，单独把它改成共享引用不能解决问题。

同尺寸 3840 × 2160、60 fps，按一次完整下载和一次完整上传估算，NV12 为 1.39 GiB/s，P010 为 2.78 GiB/s，BGRA8 为 3.71 GiB/s。数字不含行对齐、CPU 整理平面、临时纹理和驱动行为。Plays 回读解码尺寸，tiny-player 在 [适配视口](../src/player/page/render.rs#L109-L115) 后才回读。例如 4K 源显示在 1080p 视口时，tiny-player 的 BGRA8 往返约 0.93 GiB/s。不能仅凭像素格式判断整机性能。

## 改造顺序

### 1. 分离普通图像和视频帧的展示接口

参考 Plays 的 [Picture 与 PictureId](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/picture.rs#L22-L59) 和 [分支绘制](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/block/content_view.rs#L351-L375)。在 [FramePresenter](../src/player/backend.rs#L20-L26) 和 [可见帧](../src/player/page/presentation.rs#L89) 的适配边界区分 CPU 图像和不透明 GPU 帧引用。保留 `BgraImage` 兼容接口，播放引擎不依赖 GPUI。字幕继续作为独立图层。

Plays 使用 GPUI 0.2.2 和 Blade 0.7.1 的本地补丁。tiny-player 使用 GPUI 0.3.0 和 wgpu 31.0.1，当前 [wgpu 的 Surfaces 分支](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_renderer_wgpu/src/wgpu_renderer.rs#L1562) 没有绘制实现。首版可让视频入口直接登记独立 BGRA 纹理，复用彩色精灵绘制，避开 `RenderImage` 的字节上传。保留 libplacebo 处理 HDR 和 Dolby Vision。沿用[已有选型](gpui-video-comparison.md)，多硬解后端优先验证方案 A，受控的 VA-API 配置可选择方案 B。

### 2. 按完成信号回收输入与输出

借鉴 [Blade 的纹理复用](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/platform/blade/blade_yuv.rs#L241-L254) 和 [完成后回收](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/gpui/src/platform/blade/blade_renderer.rs#L2091-L2103)，分开记录三个生命周期。

| 资源 | 回收条件 |
| --- | --- |
| 输入 VA surface、FD 与平面纹理 | libplacebo 所有读取完成。保留 [DmaBufVideoFrame](../crates/tiny-playback/src/render_host/dmabuf.rs#L8-L19) 的有效引用到完成点，验证后再替换当前析构中的 [pl_gpu_finish](../crates/tiny-playback/src/libplacebo/dmabuf.rs#L17-L25) |
| 输出纹理槽位 | GPUI 的最后一次采样已完成，且当前页面和保留场景都不再引用该帧。可从三槽试起，按尺寸、格式、设备代次建池 |
| 旧会话和未展示帧 | 沿用 [presenter 的代次检查](../crates/tiny-playback/src/video_presenter.rs#L339-L363)，对未绘制的输出安排显式归还，避免等待从未提交的信号 |

把资源身份与内容身份分开。池代次和槽号定位纹理，播放会话和帧序号区分每次写入。暂停重绘可复用同一内容，复用槽位后必须看到新帧。避免以 FD 数字、裸图像句柄或 PTS 单独作缓存键。保留当前[限制映射图像跨帧缓存](../crates/tiny-playback/src/libplacebo/upload.rs#L325-L338)的做法。

Plays 还使用 [60 ms 延迟释放](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/block/graveyard.rs#L11-L30)，tiny-player 目前[延迟两个 UI 帧释放图像](../src/player/image_resources.rs#L18-L26)。两种时间规则都无法证明 GPU 已完成采样。新路径也应避免在 UI 线程或队列锁内等待 GPU。

### 3. 先做可观测性和兼容路径优化

- **诊断**　参考 [Plays 的帧类型统计](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/block/console.rs#L109-L116)，在[现有播放信息](../src/player/page/controls/stats.rs#L234-L246)分别记录硬解后端、输入形式和输出方式。统计视频回读与上传的次数及字节数、槽位等待、导入失败原因、丢帧与帧耗时。区分字幕、封面和视频纹理上传。
- **布局校验**　借鉴 [plane_fits](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/vendor/blade-graphics/src/vulkan/dma_buf.rs#L403-L428)。在[已有描述符检查](../crates/tiny-playback/src/libplacebo/dmabuf.rs#L166-L190)上，对线性布局用防溢出运算确认 `pitch >= row_bytes` 且 `offset + (height - 1) * pitch + row_bytes <= size`。非线性 modifier 需按实际布局验证。
- **调度与回收**　tiny-player 已有[音频时钟选帧和迟到丢帧](../crates/tiny-playback/src/backend/ffmpeg/playback_loop/video/scheduled_video_queue.rs#L1075-L1134)。参考 [Plays 在锁外释放跳过帧](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/player.rs#L1818-L1852) 的做法，检查[清空队列](../crates/tiny-playback/src/render_host/video_output_queue.rs#L221-L234)时是否把昂贵的析构留在锁内。
- **CPU 回传**　仅在确认此路径高频使用后，参考 Plays 的[可写缓冲复用测试](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/tests/hwaccel_hardware.rs#L10-L42)。保留原始位深，每帧重置元数据。tiny-player 已有[平面缓冲池](../crates/tiny-playback/src/render_host/slot.rs#L7-L40)，可分别测量 FFmpeg 下载目标分配和[逐行复制](../crates/tiny-playback/src/backend/ffmpeg/video.rs#L355)的开销。

### 4. 单独评估软件 SDR 的 YUV 直绘

若 CPU 已持有 NV12 或 I420，可试验由 GPUI 一次上传 YUV 并在着色器中转换，省去该分支的 libplacebo 输出回读和 BGRA 再上传。先覆盖 BT.709 SDR，验证色度位置、限幅与全幅、奇数尺寸和缩放。硬解直通继续保留原来的 GPU 输入。直接导入多平面硬解图像还涉及布局和同步，[wgpu-hal 31 的 DMA-BUF 导入接口](https://docs.rs/wgpu-hal/31.0.1/wgpu_hal/vulkan/struct.Device.html#method.texture_from_dmabuf_fd) 只接受单平面，Plays 的 CPU 平面上传代码不能替代这项工作。

## 验收依据

同片源、同视口、同硬解后端对比当前输出和新路径。确认直通帧未触发软件帧回传、`pl_tex_download` 或 GPUI 的整帧视频上传。暂停时反复重绘控件，检查纹理导入次数不再增长。连续跳转、缩放、切集和关窗时检查旧帧串入、FD、解码表面和显存占用。颜色参考 [Plays 的 YUV 测试](https://github.com/velocityzen/Plays/blob/463c7dfdc4f7769e7fcb9ce0ecdd5e7b79fa6583/src/media/tests/yuv.rs#L14-L66)，另做 P010、HDR 和字幕叠加的离屏像素对照。最后在 Wayland 和 X11 实测帧时间分布与输入响应。
