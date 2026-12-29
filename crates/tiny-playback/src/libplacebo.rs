use std::{ffi::CString, mem, os::raw::c_void, ptr, sync::Arc};

use anyhow::{Context, Result, anyhow};
use dolby_vision::rpu::{
    dovi_rpu::DoviRpu,
    profiles::{DoviProfile, profile5::Profile5},
    rpu_data_mapping::{DoviMappingMethod, RpuDataMapping},
    vdr_dm_data::VdrDmData,
};
use ffmpeg_sys_next as ffmpeg_ffi;

use super::{
    dovi::DoviFrameMetadata,
    ffmpeg_dovi::FfmpegDoviMetadata,
    ffmpeg_vulkan,
    render_host::{
        DmaBufVideoFrame, FfmpegAvBufferRef, FrameColor, RawVideoChromaSite, RawVideoFormat,
        RawVideoFrame, RawVideoPlanes, RawVideoRange, RenderSize, VulkanDecodeDevice,
        VulkanDecodeQueue, VulkanDecodeQueues, VulkanVideoFrame, frame_byte_len,
    },
};

mod color;
mod dmabuf;
mod dovi;
mod ffi;
#[cfg(target_os = "linux")]
pub(crate) mod mapped_upload;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod output;
#[cfg(target_os = "linux")]
pub(crate) mod scaling;
#[cfg(target_os = "linux")]
mod shader_cache;
pub(crate) mod timing;
mod upload;

use color::{
    OutputTextureFormat, apply_chroma_location, rect_for_size, source_color_repr,
    source_color_space, swap_red_blue_channels, target_color_repr, target_color_space,
};
use dovi::{DoviMetadataCache, apply_dovi_source_luminance_metadata};
#[cfg(test)]
use dovi::{
    DoviRenderMetadata, dovi_coefficient, dovi_matrix_coefficient,
    is_dovi_tool_profile5_default_color, map_dovi_metadata, profile5_default_dovi_color,
};
use timing::{RenderTiming, Stage};

// A leased output may outlive the renderer (resize, source replacement, exit).
// Keep the Vulkan wrapper and its FFmpeg queue callbacks alive together.
#[cfg(target_os = "linux")]
type ContextOwner = Arc<VulkanContext>;
#[cfg(not(target_os = "linux"))]
type ContextOwner = Box<VulkanContext>;

struct VulkanContext {
    vulkan: ffi::pl_vulkan,
    _decode: Option<Arc<VulkanDecodeDevice>>,
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        unsafe { ffi::pl_vulkan_destroy(&mut self.vulkan) };
    }
}

pub struct LibplaceboToneMapper {
    _context: ContextOwner,
    #[cfg(target_os = "linux")]
    upload_pool: Option<Arc<mapped_upload::UploadPool>>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    output: output::OutputPool,
    gpu: ffi::pl_gpu,
    renderer: ffi::pl_renderer,
    source_textures: [ffi::pl_tex; 4],
    target_texture: ffi::pl_tex,
    target_format: Option<OutputTextureFormat>,
    dovi_cache: DoviMetadataCache,
    vulkan_texture_cache: Vec<VulkanTextureCacheEntry>,
    vulkan_texture_generation: u64,
    vulkan_device_key: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VulkanImportQueues {
    graphics: VulkanDecodeQueue,
    compute: VulkanDecodeQueue,
    transfer: VulkanDecodeQueue,
    no_compute: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VulkanTextureKey {
    image: usize,
    format: u32,
    usage: u32,
    width: i32,
    height: i32,
}

struct VulkanTextureCacheEntry {
    key: VulkanTextureKey,
    texture: ffi::pl_tex,
    gpu: ffi::pl_gpu,
    last_used: u64,
    _hw_frames_ref: FfmpegAvBufferRef,
}

impl LibplaceboToneMapper {
    pub fn tone_map_dmabuf_to_bgra8(
        &mut self,
        input: &DmaBufVideoFrame,
        source_size: RenderSize,
        output_size: RenderSize,
        timing: &mut RenderTiming,
    ) -> Result<Vec<u8>> {
        timing.enter(Stage::Input);
        let source = unsafe { self.import_dmabuf_source_frame(input, source_size, timing)? };
        let result = unsafe { self.render_source_to_bgra8(&source.frame, output_size, timing) };
        timing.enter(Stage::InputRelease);
        source.retire(timing);
        timing.enter(Stage::Other);
        result
    }

    pub fn new() -> Result<Self> {
        unsafe {
            let vulkan = ffi::pl_vulkan_create(ptr::null(), ptr::null());
            if vulkan.is_null() {
                return Err(anyhow!("初始化 libplacebo Vulkan 设备失败"));
            }

            let gpu = (*vulkan).gpu;
            if gpu.is_null() {
                let mut vulkan = vulkan;
                ffi::pl_vulkan_destroy(&mut vulkan);
                return Err(anyhow!("libplacebo Vulkan 设备缺少 GPU"));
            }

            #[cfg(target_os = "linux")]
            shader_cache::attach(gpu);
            Self::from_vulkan(vulkan, None)
        }
    }

    pub fn new_for_vulkan_decode(device: Arc<VulkanDecodeDevice>) -> Result<Self> {
        // Validate queue flags before entering libplacebo. Older libraries can
        // return NULL VkQueues for flagged FFmpeg queues and crash on submit.
        let params = vulkan_import_params(&device)?;
        unsafe {
            let vulkan = ffi::pl_vulkan_import(ptr::null(), &params);
            if vulkan.is_null() {
                return Err(anyhow!("libplacebo 导入 FFmpeg Vulkan 设备失败"));
            }
            if (*vulkan).gpu.is_null() {
                let mut vulkan = vulkan;
                ffi::pl_vulkan_destroy(&mut vulkan);
                return Err(anyhow!("libplacebo 导入的 Vulkan 设备缺少 GPU"));
            }

            Self::from_vulkan(vulkan, Some(device))
        }
    }

    unsafe fn from_vulkan(
        vulkan: ffi::pl_vulkan,
        vulkan_device: Option<Arc<VulkanDecodeDevice>>,
    ) -> Result<Self> {
        unsafe {
            let gpu = (*vulkan).gpu;
            if gpu.is_null() {
                let mut vulkan = vulkan;
                ffi::pl_vulkan_destroy(&mut vulkan);
                return Err(anyhow!("libplacebo Vulkan 设备缺少 GPU"));
            }

            let renderer = ffi::pl_renderer_create(ptr::null(), gpu);
            if renderer.is_null() {
                let mut vulkan = vulkan;
                ffi::pl_vulkan_destroy(&mut vulkan);
                return Err(anyhow!("初始化 libplacebo renderer 失败"));
            }

            let vulkan_device_key = vulkan_device
                .as_ref()
                .map(|device| vulkan_device_key(device));
            let context = ContextOwner::new(VulkanContext {
                vulkan,
                _decode: vulkan_device,
            });
            Ok(Self {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                output: output::OutputPool::default(),
                gpu,
                renderer,
                source_textures: [ptr::null(); 4],
                target_texture: ptr::null(),
                target_format: None,
                dovi_cache: DoviMetadataCache::default(),
                vulkan_texture_cache: Vec::new(),
                vulkan_texture_generation: 0,
                vulkan_device_key,
                #[cfg(target_os = "linux")]
                upload_pool: mapped_upload::UploadPool::new(&context),
                _context: context,
            })
        }
    }

    pub fn matches_vulkan_decode_device(&self, device: &VulkanDecodeDevice) -> bool {
        self.vulkan_device_key == Some(vulkan_device_key(device))
    }

    pub fn tone_map_to_bgra8(
        &mut self,
        input: &RawVideoFrame,
        source_size: RenderSize,
        output_size: RenderSize,
        timing: &mut RenderTiming,
    ) -> Result<Vec<u8>> {
        if output_size.width == 0 || output_size.height == 0 {
            return Err(anyhow!("invalid video frame dimensions"));
        }

        unsafe {
            timing.enter(Stage::Input);
            let source = self.upload_source_frame(input, source_size, timing)?;
            self.render_source_to_bgra8(&source.frame, output_size, timing)
        }
    }

    unsafe fn render_source_to_bgra8(
        &mut self,
        source: &ffi::pl_frame,
        output_size: RenderSize,
        timing: &mut RenderTiming,
    ) -> Result<Vec<u8>> {
        if output_size.width == 0 || output_size.height == 0 {
            return Err(anyhow!("invalid video frame dimensions"));
        }
        unsafe {
            timing.enter(Stage::PoolPrepare);
            let output_format = self.ensure_target_texture(output_size)?;
            let target = self.target_frame(output_size, self.target_texture);

            if !timing.render_image(self.renderer, source, &target, timing::Scaling::Quality) {
                return Err(anyhow!("libplacebo 渲染 HDR 视频帧失败"));
            }

            self.download_target(output_size, output_format, timing)
        }
    }

    pub fn tone_map_vulkan_to_bgra8(
        &mut self,
        input: &VulkanVideoFrame,
        source_size: RenderSize,
        output_size: RenderSize,
        timing: &mut RenderTiming,
    ) -> Result<Vec<u8>> {
        if output_size.width == 0 || output_size.height == 0 {
            return Err(anyhow!("invalid video frame dimensions"));
        }

        unsafe {
            timing.enter(Stage::Input);
            let mut source = self.wrap_vulkan_source_frame(input, source_size, timing)?;
            timing.enter(Stage::PoolPrepare);
            let output_format = self.ensure_target_texture(output_size)?;
            let target = self.target_frame(output_size, self.target_texture);

            timing.enter(Stage::Input);
            let mut vulkan_access = source.release_vulkan_images_for_render(input)?;
            let rendered = timing.render_image(
                self.renderer,
                &source.frame,
                &target,
                timing::Scaling::Quality,
            );
            timing.enter(Stage::InputRelease);
            source.hold_vulkan_images_after_render(self.gpu, &mut vulkan_access)?;
            if !rendered {
                return Err(anyhow!("libplacebo 渲染 Vulkan 视频帧失败"));
            }

            self.download_target(output_size, output_format, timing)
        }
    }

    unsafe fn download_target(
        &self,
        output_size: RenderSize,
        output_format: OutputTextureFormat,
        timing: &mut RenderTiming,
    ) -> Result<Vec<u8>> {
        unsafe {
            timing.enter(Stage::Bgra);
            let len = frame_byte_len(output_size)?;
            let mut pixels = Vec::<u8>::with_capacity(len);
            let mut transfer = mem::zeroed::<ffi::pl_tex_transfer_params>();
            transfer.tex = self.target_texture;
            transfer.row_pitch = usize::try_from(output_size.width)
                .ok()
                .and_then(|width| width.checked_mul(4))
                .ok_or_else(|| anyhow!("video frame row is too large"))?;
            transfer.ptr = pixels.as_mut_ptr().cast::<c_void>();

            timing.enter(Stage::Readback);
            if !ffi::pl_tex_download(self.gpu, &transfer) {
                return Err(anyhow!("libplacebo 读取视频帧失败"));
            }
            timing.enter(Stage::Bgra);
            pixels.set_len(len);

            if output_format == OutputTextureFormat::Rgba {
                swap_red_blue_channels(&mut pixels);
            }
            timing.enter(Stage::Other);
            Ok(pixels)
        }
    }
}

impl Drop for VulkanTextureCacheEntry {
    fn drop(&mut self) {
        if !self.gpu.is_null() && !self.texture.is_null() {
            unsafe {
                ffi::pl_tex_destroy(self.gpu, &mut self.texture);
            }
        }
    }
}

fn vulkan_import_queues(queues: VulkanDecodeQueues) -> VulkanImportQueues {
    VulkanImportQueues {
        graphics: queues.graphics,
        compute: queues.compute.unwrap_or(queues.graphics),
        transfer: queues.transfer.unwrap_or(queues.graphics),
        no_compute: queues.compute.is_none(),
    }
}

fn pl_queue(queue: VulkanDecodeQueue, queue_flags: u32) -> Result<ffi::pl_vulkan_queue> {
    #[cfg(not(libplacebo_vulkan_queue_flags))]
    if queue_flags != 0 {
        return Err(anyhow!(
            "libplacebo 不支持 Vulkan 队列创建标志 {queue_flags:#x}；导入 FFmpeg 设备需要 libplacebo API 365 或包含 pl_vulkan_queue.flags 的修复版本"
        ));
    }
    Ok(ffi::pl_vulkan_queue {
        index: queue.index,
        count: queue.count,
        #[cfg(libplacebo_vulkan_queue_flags)]
        flags: queue_flags,
    })
}

fn vulkan_import_params(device: &VulkanDecodeDevice) -> Result<ffi::pl_vulkan_import_params> {
    let queues = vulkan_import_queues(device.queues);
    let graphics = pl_queue(queues.graphics, device.queue_flags)?;
    let compute = pl_queue(queues.compute, device.queue_flags)?;
    let transfer = pl_queue(queues.transfer, device.queue_flags)?;
    tracing::debug!(
        queue_flags = device.queue_flags,
        graphics = ?queues.graphics,
        compute = ?queues.compute,
        transfer = ?queues.transfer,
        "importing FFmpeg Vulkan queues into libplacebo"
    );
    unsafe {
        let mut params = mem::zeroed::<ffi::pl_vulkan_import_params>();
        params.instance = device.instance as ffi::VkInstance;
        params.get_proc_addr = get_proc_addr_from_usize(device.get_proc_addr);
        params.phys_device = device.physical_device as ffi::VkPhysicalDevice;
        params.device = device.device as ffi::VkDevice;
        params.extensions = device.extensions as *const *const i8;
        params.num_extensions = device.num_extensions;
        params.features = device.features as *const ffi::VkPhysicalDeviceFeatures2;
        params.queue_graphics = graphics;
        params.queue_compute = compute;
        params.queue_transfer = transfer;
        params.no_compute = queues.no_compute;
        params.lock_queue = Some(lock_ffmpeg_vulkan_queue);
        params.unlock_queue = Some(unlock_ffmpeg_vulkan_queue);
        params.queue_ctx = vulkan_device_context_from_ref(device.device_ref()).cast();
        Ok(params)
    }
}

fn vulkan_device_key(device: &VulkanDecodeDevice) -> usize {
    device.device_ref() as usize
}

fn get_proc_addr_from_usize(address: usize) -> ffi::PFN_vkGetInstanceProcAddr {
    if address == 0 {
        None
    } else {
        Some(unsafe {
            mem::transmute::<
                usize,
                unsafe extern "C" fn(ffi::VkInstance, *const i8) -> ffi::PFN_vkVoidFunction,
            >(address)
        })
    }
}

unsafe fn vulkan_device_context_from_ref(
    device_ref: *mut ffmpeg_ffi::AVBufferRef,
) -> *mut ffmpeg_vulkan::AVHWDeviceContext {
    if device_ref.is_null() {
        return ptr::null_mut();
    }
    unsafe { (*device_ref).data as *mut ffmpeg_vulkan::AVHWDeviceContext }
}

unsafe extern "C" fn lock_ffmpeg_vulkan_queue(ctx: *mut c_void, qf: u32, qidx: u32) {
    unsafe {
        let device = ctx as *mut ffmpeg_vulkan::AVHWDeviceContext;
        if device.is_null() {
            return;
        }
        let vulkan = (*device).hwctx as *mut ffmpeg_vulkan::AVVulkanDeviceContext;
        if let Some(lock_queue) = vulkan.as_ref().and_then(|vulkan| vulkan.lock_queue) {
            lock_queue(device, qf, qidx);
        }
    }
}

unsafe extern "C" fn unlock_ffmpeg_vulkan_queue(ctx: *mut c_void, qf: u32, qidx: u32) {
    unsafe {
        let device = ctx as *mut ffmpeg_vulkan::AVHWDeviceContext;
        if device.is_null() {
            return;
        }
        let vulkan = (*device).hwctx as *mut ffmpeg_vulkan::AVVulkanDeviceContext;
        if let Some(unlock_queue) = vulkan.as_ref().and_then(|vulkan| vulkan.unlock_queue) {
            unlock_queue(device, qf, qidx);
        }
    }
}

impl Drop for LibplaceboToneMapper {
    fn drop(&mut self) {
        unsafe {
            if !self.renderer.is_null() {
                ffi::pl_renderer_destroy(&mut self.renderer);
            }
            for texture in &mut self.source_textures {
                if !texture.is_null() {
                    ffi::pl_tex_destroy(self.gpu, texture);
                }
            }
            if !self.target_texture.is_null() {
                ffi::pl_tex_destroy(self.gpu, &mut self.target_texture);
            }
            self.vulkan_texture_cache.clear();
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            self.output.clear();
        }
    }
}

#[cfg(test)]
mod tests;
