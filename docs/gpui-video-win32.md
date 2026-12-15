# Windows 视频输出 · GPUI D3D11 与 Vulkan 共享纹理

Windows 窗口默认尝试共享纹理。播放时打开 **Display → Video Path**，查看最近一次渲染的输入和输出。**Rendered** 统计当前播放器生成的共享帧、首次导入次数、CPU 帧及其字节数。刚切换尺寸、设备或片源时可以重新分配纹理。

| Video Path | 视频像素经过 CPU 的位置 |
| --- | --- |
| `Vulkan → D3D11` | Vulkan 解码帧直接交给 libplacebo，GPUI 采样共享显存。应用无需在 CPU 上中转整帧视频像素 |
| `CPU YUV → D3D11` | 软件解码后上传 YUV，处理后的 BGRA8 留在 GPU |
| `Vulkan → CPU BGRA` 或 `CPU YUV → CPU BGRA` | 最终输出经过 CPU 图像路径，可能还有解码帧回传 |
| `BGRA → CPU BGRA` | 输入已经是 CPU 图像，直接沿用已有路径 |

这些计数包含上屏前被丢弃的结果。硬解直通仍有色彩转换、HDR 映射、合成和同步开销。统计范围限于播放引擎输出，不覆盖字幕、封面、操作系统合成或驱动内部复制。要确认整段播放都走直通路径，请结合输入类型和 CPU 视频字节增量检查。

## 一帧如何交给窗口

1. [窗口适配器](../src/player/image_resources/win32.rs) 从当前 GPUI 图集取得设备和窗口标识。播放引擎只接触 [Win32Output 契约](../crates/tiny-playback/src/win32_output.rs)、句柄和帧引用。
2. [D3D11 渲染器](../vendor/gpui_renderer_d3d11/src/directx_atlas/video.rs) 按显卡 LUID 校验同一适配器。它在 GPUI 设备上分配单层、单采样、单 mip 的 `DXGI_FORMAT_B8G8R8A8_UNORM` 纹理，创建采样视图和初值为零的共享栅栏。每个槽位只导出一次[纹理 NT 句柄](https://learn.microsoft.com/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgiresource1-createsharedhandle)和[栅栏 NT 句柄](https://learn.microsoft.com/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-createsharedhandle)。
3. [Vulkan 导入端](../crates/tiny-playback/src/libplacebo/output/win32.rs) 使用 libplacebo 当前的设备和加载器。它查询外部图像与时间线信号量导入能力，取纹理和 Vulkan 图像支持的内存类型交集，为图像绑定专用内存。D3D11 栅栏永久导入 Vulkan 时间线信号量。导入完成或出错时关闭两枚 NT 句柄。
4. libplacebo 用 `pl_vulkan_wrap` 包装图像，直接将最终 SDR 图像写到这块显存。交出时通过 `pl_vulkan_hold_ex` 切换到 `GENERAL`，交给外部队列并提交完成信号。GPUI 用原有的彩色精灵绘制视频，字幕、控件和裁剪仍由窗口合成。
5. [窗口绘制](../vendor/gpui_renderer_d3d11/src/directx_renderer.rs) 在同一个 D3D11 即时上下文里依次调用 `Wait`、绘制、解绑采样视图、`Signal` 和 `Flush`。窗口线程只提交 GPU 命令，常规复用无需 CPU 等待 GPU 空闲。播放线程不会调用即时上下文。

### 跳帧与重绘

[输出池](../crates/tiny-playback/src/libplacebo/output.rs) 按窗口设备标识和尺寸管理最多三个槽位。每个槽位独立使用一条时间线。GPUI 页面、当前场景与缓存回放均持有帧引用，最后一个引用释放后播放线程才能提交下一次写入。

| 同一个槽位的操作 | 等待值 | 提交的新值 |
| --- | --- | --- |
| Vulkan 首次写入 | 无 | 1 |
| D3D11 绘制 | 1 | 2 |
| 暂停后 D3D11 重绘 | 2 | 3 |
| 旧帧引用全部释放，Vulkan 覆盖 | 3 | 4 |
| 上一帧未展示就被丢弃，Vulkan 再次覆盖 | 4 | 5 |

每次复用都通过 `pl_vulkan_release_ex` 等待最后一次实际提交的信号。未展示的帧可直接等待生产者自己的完成值。D3D11 提交失败会冻结该槽位的复用。窗口设备重建后会更新标识，旧场景无法通过旧图块编号读取新设备的纹理。缩放、关闭或更换设备时，生产者在销毁 Vulkan 导入资源前清空相关 GPU 工作，仍被场景引用的 D3D11 资源可以继续存活。

## 兼容与回退

- 要求 D3D11 设备提供 `ID3D11Device5`、`ID3D11DeviceContext4` 和共享栅栏。Vulkan 设备需启用 `VK_KHR_external_memory_win32` 和 `VK_KHR_external_semaphore_win32`，并支持 [D3D11 纹理](https://docs.vulkan.org/refpages/latest/refpages/source/VkExternalMemoryHandleTypeFlagBits.html)和[共享栅栏导入](https://docs.vulkan.org/refpages/latest/refpages/source/VkExternalSemaphoreHandleTypeFlagBits.html)。Vulkan 的 D3D11 和 D3D12 栅栏句柄类型是别名。
- 双显卡机器若窗口和播放引擎选择不同 GPU，或分配、导入、交接失败，当前输入改走 CPU BGRA。同一设备标识下停止反复尝试失败的输出。三个槽位均被占用时仅当前帧回退。解码模式及其失败策略仍由 `TINY_HWDEC` 控制。
- 在 PowerShell 启动进程前设置 `$env:TINY_PLAYER_D3D11_SHARED = '0'` 可关闭共享，使用 `Remove-Item Env:TINY_PLAYER_D3D11_SHARED` 恢复默认。关闭共享后常见 YUV 输入仍需要 Vulkan 和 libplacebo。
- 共享可用时日志包含 `video output: shared BGRA8, external timeline` 和 `backend="D3D11"`。引擎导入失败时搜索 `shared output unavailable` 查看原因。窗口本身缺少共享接口或开关关闭时直接使用兼容路径。

## Windows 原生验收

按 [Windows 构建说明](windows-packaging.md) 准备 SDK。测试需要可见桌面、具备共享能力的同一块 GPU 和带 libx264 的 FFmpeg 命令行工具。若 PATH 中的 FFmpeg 不含 libx264，可将 `TINY_TEST_FFMPEG` 设为具备该编码器的可执行文件路径。播放器仍加载工程 SDK 中的 DLL。

```powershell
.\scripts\package-windows.ps1 -Mode Prepare
$env:TINY_HWDEC = 'off'
cargo test --locked --lib win32_shared_video_window -- --ignored --nocapture --test-threads=1
$env:TINY_HWDEC = 'force-vulkan'
cargo test --locked --lib win32_shared_video_window -- --ignored --nocapture --test-threads=1
Remove-Item Env:TINY_HWDEC
```

[窗口测试](../src/player/image_resources/win32/tests.rs) 检查红蓝色块、绿色覆盖层、逐帧变化、暂停重绘、跳转和尺寸切换。前 24 帧要求 CPU 视频输出为零。随后故意占用全部槽位并模拟分配失败，检查回退、恢复、未绘制帧复用及生产者关闭后的重绘。截图只用于测试校验。

实机还应检查双显卡、设备重建和长时间播放。对照关闭共享前后的播放统计，在 PIX 或 GPUView 中检查等待与信号顺序，确认稳定播放没有逐帧视频读回和重新上传。Linux 上的 Windows 目标检查覆盖 Rust 与原生头文件接口，无法运行 D3D11、编译正式 HLSL 或验证驱动行为。
