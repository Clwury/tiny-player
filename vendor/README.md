# GPUI fork

Cargo patches four crates from the GPUI 0.3.0 release. All retain their upstream Apache 2.0 licenses. These directories are dependencies and are excluded from the application workspace.

| Crate | Original crate archive SHA-256 | Local changes |
| --- | --- | --- |
| [gpui](gpui/LICENSE-APACHE) | `92c8921628e3982138048a3f759d156040a440ca299c99977a8472e4c311035c` | Linux and Windows external atlas tiles in `RenderImage`, window painting, scene retention and replay, atlas identity, Apple surface color metadata |
| [gpui_platform_apple](gpui_platform_apple/LICENSE-APACHE) | `40c66e5c761edd470af0006b280667165bc660767e4baf1f426eed6315ee7c52` | Native CoreVideo plane sampling, Metal HDR and EDR, video uniforms generated from tiny-video-color and half-float testing |
| [gpui_renderer_wgpu](gpui_renderer_wgpu/LICENSE-APACHE) | `4e18c61ed6fc8c58788a14d847138a601f80e35298c7a51c03e5063624ab1a60` | Linux Vulkan device negotiation, dedicated DMA-BUF imports and retirement, polychrome sampling clamped to each tile |
| [gpui_renderer_d3d11](gpui_renderer_d3d11/LICENSE-APACHE) | `45d177a9bb51b2ce8ec40209b89bee463d9571e4cb6844546ee8455512e07447` | Dedicated BGRA8 textures, NT handles, shared fences, per-draw synchronization and device replacement |

The local copies contain the published library sources, licenses, build inputs and normalized manifests. Example, benchmark and integration-test targets are omitted. The wgpu renderer uses the same ash version as wgpu-hal. The macOS AppKit backend still comes from Cargo. The shared Apple renderer lives here. The [macOS guide](../docs/gpui-video-macos.md) covers the renderer changes and their [Plays](LICENSE-Plays-MIT) reference.

When updating, compare the published archives with the local copies. Review the changes in `assets.rs`, `window.rs`, `platform.rs`, `scene.rs`, `wgpu_context.rs`, `wgpu_atlas.rs`, `wgpu_atlas/dmabuf.rs` and `shaders.wgsl`. Check wgpu's HAL texture initialization rules, queue semaphore submission and FD ownership before changing wgpu versions. The [Linux video guide](../docs/gpui-video-dmabuf.md) lists the application-level tests that exercise the fork. For D3D11, review `directx_atlas/video.rs`, device replacement in `directx_atlas.rs`, and the polychrome draw in `directx_renderer.rs`. Run the [Windows video test](../docs/gpui-video-win32.md) on a native desktop.
