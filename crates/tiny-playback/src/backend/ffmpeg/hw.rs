#[cfg(not(target_os = "macos"))]
use std::env;
use std::sync::atomic::AtomicUsize;
use std::{os::raw::c_int, ptr, sync::Arc};

use crate::HardwareDecodeBackend;
pub(super) use crate::HardwareDecodeMode;
#[cfg(not(target_os = "macos"))]
use crate::ffmpeg_vulkan as vulkan_ffi;
use crate::render_host::{FfmpegAvBufferRef, VulkanDecodeDevice};
#[cfg(not(target_os = "macos"))]
use crate::render_host::{
    RawVideoFormat, RenderSize, VulkanDecodeQueue, VulkanDecodeQueues, VulkanVideoPlane,
};
use ffmpeg_sys_next as ffi;

#[cfg(not(target_os = "macos"))]
use super::VULKAN_DECODED_VIDEO_QUEUE_LIMIT_FRAMES;
use super::ffmpeg_error;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod surface;
pub(super) mod transfer;
mod vaapi;
pub(super) use vaapi::{download_vaapi_frame, find_vaapi_decoder};
mod auto;
pub(super) use auto::AutoDecodePlan;

#[cfg(not(target_os = "macos"))]
const TINY_VULKAN_EXTRA_HW_FRAMES_ENV: &str = "TINY_VULKAN_EXTRA_HW_FRAMES";
#[cfg(not(target_os = "macos"))]
const MPV_VULKAN_EXTRA_HW_FRAMES: c_int = 6;
// mpv's six-frame default is sufficient for its demand-driven VO pipeline.
// tiny retains hardware frames in its asynchronous scheduled queue, decoder
// result queue, prepare worker, recovery staging, and VO queue. In particular,
// a healthy 30 fps trace owned 33-35 frames at steady state and 41 during a
// bounded recovery. Size the caller reserve from the scheduled queue's hard
// limit so it cannot silently drift below tiny's normal external ownership.
#[cfg(not(target_os = "macos"))]
const TINY_VULKAN_EXTRA_HW_FRAMES: c_int = VULKAN_DECODED_VIDEO_QUEUE_LIMIT_FRAMES as c_int;
#[cfg(not(target_os = "macos"))]
const TINY_VULKAN_EXTRA_HW_FRAMES_MAX: c_int = 64;
#[cfg(not(target_os = "macos"))]
const VK_QUEUE_GRAPHICS_BIT: u32 = 0x0000_0001;
#[cfg(not(target_os = "macos"))]
const VK_QUEUE_COMPUTE_BIT: u32 = 0x0000_0002;
#[cfg(not(target_os = "macos"))]
const VK_QUEUE_TRANSFER_BIT: u32 = 0x0000_0004;

pub(super) struct VideoHwDecodeContext {
    pixel_format: ffi::AVPixelFormat,
    device: VideoHwDecodeDevice,
}

enum VideoHwDecodeDevice {
    #[cfg(not(target_os = "macos"))]
    Vulkan(Arc<VulkanDecodeDevice>),
    #[cfg(target_os = "macos")]
    VideoToolbox {
        device: FfmpegAvBufferRef,
        copyback: bool,
        queued_surfaces: Arc<AtomicUsize>,
    },
    #[cfg(target_os = "linux")]
    Vaapi(FfmpegAvBufferRef),
    #[cfg(target_os = "linux")]
    VaapiVulkan {
        device: FfmpegAvBufferRef,
        mapper: vaapi::vulkan::VaapiVulkanMapper,
    },
}

#[cfg(not(target_os = "macos"))]
impl VideoHwDecodeContext {
    pub(super) fn try_create(codec: *const ffi::AVCodec) -> std::result::Result<Self, String> {
        let config = find_vulkan_hw_config(codec)
            .ok_or_else(|| "FFmpeg 解码器不支持 Vulkan 硬件帧输出".to_string())?;
        Ok(Self {
            pixel_format: config.pixel_format,
            device: VideoHwDecodeDevice::Vulkan(create_vulkan_device()?),
        })
    }

    pub(super) fn try_create_for_auto(
        codec: *const ffi::AVCodec,
        candidate: HardwareDecodeMode,
        plan: &AutoDecodePlan,
    ) -> Result<Self, String> {
        if candidate == HardwareDecodeMode::ForceVulkan {
            let config = find_vulkan_hw_config(codec)
                .ok_or_else(|| "FFmpeg 解码器不支持 Vulkan 硬件帧输出".to_string())?;
            return Ok(Self {
                pixel_format: config.pixel_format,
                device: VideoHwDecodeDevice::Vulkan(plan.vulkan_device()?),
            });
        }
        #[cfg(target_os = "linux")]
        {
            let device = vaapi::create_device_on(codec, plan.vaapi_device_path()?)?;
            let device = if candidate == HardwareDecodeMode::ForceVaapiVulkan {
                let mapper = vaapi::vulkan::VaapiVulkanMapper::new(&device)?;
                VideoHwDecodeDevice::VaapiVulkan { device, mapper }
            } else {
                VideoHwDecodeDevice::Vaapi(device)
            };
            Ok(Self {
                pixel_format: ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
                device,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("VA-API 硬件解码仅支持 Linux".to_string())
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn create_vulkan_device() -> Result<Arc<VulkanDecodeDevice>, String> {
    let mut device_ref = ptr::null_mut();
    let result = unsafe {
        ffi::av_hwdevice_ctx_create(
            &mut device_ref,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
            ptr::null(),
            ptr::null_mut(),
            0,
        )
    };
    if result < 0 {
        unsafe { ffi::av_buffer_unref(&mut device_ref) };
        return Err(format!(
            "FFmpeg 创建 Vulkan 硬解设备失败：code={result}, error={}",
            ffmpeg_error(result)
        ));
    }

    let device = match vulkan_decode_device_from_ref(device_ref) {
        Ok(device) => device,
        Err(error) => {
            unsafe { ffi::av_buffer_unref(&mut device_ref) };
            return Err(error);
        }
    };
    unsafe { ffi::av_buffer_unref(&mut device_ref) };

    Ok(Arc::new(device))
}

impl VideoHwDecodeContext {
    #[cfg(target_os = "macos")]
    fn create_videotoolbox_device() -> Result<FfmpegAvBufferRef, String> {
        let mut reference = ptr::null_mut();
        let result = unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut reference,
                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        if result < 0 {
            unsafe { ffi::av_buffer_unref(&mut reference) };
            return Err(format!(
                "FFmpeg 创建 VideoToolbox 设备失败：{}",
                ffmpeg_error(result)
            ));
        }
        let device = FfmpegAvBufferRef::new_ref(reference).map_err(|e| e.to_string());
        unsafe { ffi::av_buffer_unref(&mut reference) };
        device
    }

    #[cfg(target_os = "macos")]
    pub(super) fn try_create_videotoolbox(
        copyback: bool,
        plan: Option<&AutoDecodePlan>,
    ) -> Result<Self, String> {
        let device = match plan {
            Some(plan) => plan.videotoolbox_device(),
            None => Self::create_videotoolbox_device(),
        }?;
        Ok(Self {
            pixel_format: ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
            device: VideoHwDecodeDevice::VideoToolbox {
                device,
                copyback,
                queued_surfaces: Arc::default(),
            },
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn try_create_vaapi(
        codec: *const ffi::AVCodec,
        map_to_vulkan: bool,
    ) -> std::result::Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let device = vaapi::create_device(codec)?;
            let device = if map_to_vulkan {
                let mapper = vaapi::vulkan::VaapiVulkanMapper::new(&device)?;
                VideoHwDecodeDevice::VaapiVulkan { device, mapper }
            } else {
                VideoHwDecodeDevice::Vaapi(device)
            };
            Ok(Self {
                pixel_format: ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
                device,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (codec, map_to_vulkan);
            Err("VA-API 硬件解码仅支持 Linux".to_string())
        }
    }

    pub(super) fn pixel_format(&self) -> ffi::AVPixelFormat {
        self.pixel_format
    }

    pub(super) fn backend(&self) -> HardwareDecodeBackend {
        match &self.device {
            #[cfg(target_os = "macos")]
            VideoHwDecodeDevice::VideoToolbox {
                copyback: false, ..
            } => HardwareDecodeBackend::VideoToolbox,
            #[cfg(target_os = "macos")]
            VideoHwDecodeDevice::VideoToolbox { copyback: true, .. } => {
                HardwareDecodeBackend::VideoToolboxCopy
            }
            #[cfg(not(target_os = "macos"))]
            VideoHwDecodeDevice::Vulkan(_) => HardwareDecodeBackend::Vulkan,
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::Vaapi(_) => HardwareDecodeBackend::Vaapi,
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::VaapiVulkan { .. } => HardwareDecodeBackend::VaapiVulkan,
        }
    }

    pub(super) fn device(&self) -> Option<Arc<VulkanDecodeDevice>> {
        match &self.device {
            #[cfg(target_os = "macos")]
            VideoHwDecodeDevice::VideoToolbox { .. } => None,
            #[cfg(not(target_os = "macos"))]
            VideoHwDecodeDevice::Vulkan(device) => Some(device.clone()),
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::Vaapi(_) => None,
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::VaapiVulkan { mapper, .. } => Some(mapper.device()),
        }
    }

    fn device_ref(&self) -> *mut ffi::AVBufferRef {
        match &self.device {
            #[cfg(target_os = "macos")]
            VideoHwDecodeDevice::VideoToolbox { device, .. } => device.as_ptr(),
            #[cfg(not(target_os = "macos"))]
            VideoHwDecodeDevice::Vulkan(device) => device.device_ref(),
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::Vaapi(device) => device.as_ptr(),
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::VaapiVulkan { device, .. } => device.as_ptr(),
        }
    }

    pub(super) fn prepare_vaapi_frame(
        &self,
        frame: *const ffi::AVFrame,
    ) -> std::result::Result<super::AvFrame, String> {
        #[cfg(target_os = "linux")]
        if let VideoHwDecodeDevice::VaapiVulkan { mapper, .. } = &self.device {
            return mapper.map(frame);
        }
        download_vaapi_frame(frame)
    }

    pub(super) fn attach_to_decoder(
        &self,
        context: *mut ffi::AVCodecContext,
    ) -> std::result::Result<(), String> {
        let device_ref = unsafe { ffi::av_buffer_ref(self.device_ref()) };
        if device_ref.is_null() {
            return Err("FFmpeg 复制硬解设备引用失败".to_string());
        }
        // VideoToolbox only needs the device. The two other backends
        // configure their own thread and surface reserves below.
        unsafe { (*context).hw_device_ctx = device_ref };
        #[cfg(target_os = "linux")]
        if self.pixel_format == ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
            // Copyback completes in receive_frames before output is queued, so
            // asynchronous queues retain CPU buffers instead of VA surfaces.
            // FFmpeg budgets the decoder DPB and threads; copyback only needs
            // a small caller reserve, independent of the output queue.
            const COPYBACK_EXTRA_HW_FRAMES: c_int = 6;
            // The global eight-frame admission threshold leaves room for
            // submitted packets and the DPB, including 32-surface drivers.
            let reserve = if matches!(self.device, VideoHwDecodeDevice::VaapiVulkan { .. }) {
                16
            } else {
                COPYBACK_EXTRA_HW_FRAMES
            };
            unsafe {
                (*context).extra_hw_frames = (*context).extra_hw_frames.max(reserve);
            }
            tracing::debug!(
                extra_hw_frames = unsafe { (*context).extra_hw_frames },
                backend = ?self.backend(),
                "configured VA-API decode surface reserve"
            );
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        configure_vulkan_output(context);
        Ok(())
    }

    pub(super) fn mapped_surface_counter(&self) -> Option<Arc<AtomicUsize>> {
        match &self.device {
            #[cfg(target_os = "macos")]
            VideoHwDecodeDevice::VideoToolbox {
                queued_surfaces, ..
            } => Some(Arc::clone(queued_surfaces)),
            #[cfg(target_os = "linux")]
            VideoHwDecodeDevice::VaapiVulkan { mapper, .. } => Some(mapper.surface_counter()),
            #[cfg(not(target_os = "macos"))]
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn track_videotoolbox_frame(&self, frame: *mut ffi::AVFrame) -> Result<(), String> {
        let VideoHwDecodeDevice::VideoToolbox {
            queued_surfaces, ..
        } = &self.device;
        surface::track_surface(frame, queued_surfaces)
            .map_err(|error| format!("VideoToolbox {error}"))
    }
}

#[cfg(not(target_os = "macos"))]
fn configure_vulkan_output(context: *mut ffi::AVCodecContext) {
    let decoder_threads = unsafe { (*context).thread_count };
    let requested_extra_hw_frames =
        configured_vulkan_extra_hw_frames().unwrap_or(TINY_VULKAN_EXTRA_HW_FRAMES);
    unsafe {
        (*context).extra_hw_frames = (*context).extra_hw_frames.max(requested_extra_hw_frames);
        // Match mpv's vd_lavc hardware setup. FFmpeg has already selected
        // the requested Vulkan configuration, so a conservative stream
        // level declaration must not constrain the attached decoder. tiny
        // imports the returned VkImages directly and already budgets the
        // externally retained AVFrames above, so avoid an extra implicit
        // device copy just as mpv does.
        (*context).hwaccel_flags = vulkan_hwaccel_flags((*context).hwaccel_flags);
    }
    tracing::debug!(
        decoder_threads,
        mpv_extra_hw_frames = MPV_VULKAN_EXTRA_HW_FRAMES,
        tiny_extra_hw_frames = TINY_VULKAN_EXTRA_HW_FRAMES,
        requested_extra_hw_frames,
        extra_hw_frames = unsafe { (*context).extra_hw_frames },
        hwaccel_flags = unsafe { (*context).hwaccel_flags },
        "configured Vulkan decode surface reserve for asynchronous output ownership"
    );
}

#[cfg(not(target_os = "macos"))]
fn vulkan_hwaccel_flags(existing: c_int) -> c_int {
    existing | ffi::AV_HWACCEL_FLAG_IGNORE_LEVEL | ffi::AV_HWACCEL_FLAG_UNSAFE_OUTPUT
}

#[cfg(not(target_os = "macos"))]
fn parse_vulkan_extra_hw_frames(value: &str) -> Option<Option<c_int>> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    value
        .parse::<c_int>()
        .ok()
        .filter(|frames| {
            (MPV_VULKAN_EXTRA_HW_FRAMES..=TINY_VULKAN_EXTRA_HW_FRAMES_MAX).contains(frames)
        })
        .map(Some)
}

#[cfg(not(target_os = "macos"))]
fn configured_vulkan_extra_hw_frames() -> Option<c_int> {
    let Ok(value) = env::var(TINY_VULKAN_EXTRA_HW_FRAMES_ENV) else {
        return None;
    };
    match parse_vulkan_extra_hw_frames(&value) {
        Some(frames) => frames,
        None => {
            tracing::warn!(
                value,
                min_frames = MPV_VULKAN_EXTRA_HW_FRAMES,
                max_frames = TINY_VULKAN_EXTRA_HW_FRAMES_MAX,
                "ignored invalid TINY_VULKAN_EXTRA_HW_FRAMES; using default surface reserve"
            );
            None
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VulkanHwConfig {
    pixel_format: ffi::AVPixelFormat,
}

#[cfg(not(target_os = "macos"))]
fn find_vulkan_hw_config(codec: *const ffi::AVCodec) -> Option<VulkanHwConfig> {
    supports_hw_config(
        codec,
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
        ffi::AVPixelFormat::AV_PIX_FMT_VULKAN,
    )
    .then_some(VulkanHwConfig {
        pixel_format: ffi::AVPixelFormat::AV_PIX_FMT_VULKAN,
    })
}

pub(super) fn find_hardware_decoder(
    preferred: *const ffi::AVCodec,
    mode: HardwareDecodeMode,
) -> Result<*const ffi::AVCodec, String> {
    let (device_type, pixel_format, name) = if mode.uses_videotoolbox() {
        (
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
            "VideoToolbox",
        )
    } else if mode.uses_vaapi() {
        (
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
            "VA-API",
        )
    } else {
        (
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
            ffi::AVPixelFormat::AV_PIX_FMT_VULKAN,
            "Vulkan",
        )
    };
    if preferred.is_null() {
        return Err(format!("FFmpeg 未找到可用的 {name} 解码器"));
    }
    if supports_hw_config(preferred, device_type, pixel_format) {
        return Ok(preferred);
    }
    let codec_id = unsafe { (*preferred).id };
    let mut state = ptr::null_mut();
    loop {
        let codec = unsafe { ffi::av_codec_iterate(&mut state) };
        if codec.is_null() {
            return Err(format!("FFmpeg 解码器不支持 {name} 硬件帧输出"));
        }
        if unsafe { ffi::av_codec_is_decoder(codec) != 0 && (*codec).id == codec_id }
            && supports_hw_config(codec, device_type, pixel_format)
        {
            return Ok(codec);
        }
    }
}

fn supports_hw_config(
    codec: *const ffi::AVCodec,
    device_type: ffi::AVHWDeviceType,
    pixel_format: ffi::AVPixelFormat,
) -> bool {
    if codec.is_null() {
        return false;
    }

    let mut index = 0;
    loop {
        let config = unsafe { ffi::avcodec_get_hw_config(codec, index) };
        if config.is_null() {
            return false;
        }

        let config = unsafe { &*config };
        let has_device_ctx =
            config.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int != 0;
        if has_device_ctx && config.device_type == device_type && config.pix_fmt == pixel_format {
            return true;
        }
        index += 1;
    }
}

#[cfg(not(target_os = "macos"))]
fn vulkan_decode_device_from_ref(
    device_ref: *mut ffi::AVBufferRef,
) -> std::result::Result<VulkanDecodeDevice, String> {
    if device_ref.is_null() {
        return Err("FFmpeg Vulkan 设备引用为空".to_string());
    }
    let hw_device = unsafe { (*device_ref).data as *mut ffi::AVHWDeviceContext };
    if hw_device.is_null() {
        return Err("FFmpeg Vulkan 设备缺少 AVHWDeviceContext".to_string());
    }
    let vulkan = unsafe { (*hw_device).hwctx as *const vulkan_ffi::AVVulkanDeviceContext };
    if vulkan.is_null() {
        return Err("FFmpeg Vulkan 设备缺少 AVVulkanDeviceContext".to_string());
    }

    let vulkan = unsafe { &*vulkan };
    let queues = select_decode_queues(vulkan)?;
    let buffer_ref = FfmpegAvBufferRef::new_ref(device_ref).map_err(|error| error.to_string())?;
    Ok(VulkanDecodeDevice::new(
        buffer_ref,
        vulkan.inst as usize,
        vulkan
            .get_proc_addr
            .map(|function| function as usize)
            .unwrap_or(0),
        vulkan.phys_dev as usize,
        vulkan.act_dev as usize,
        vulkan.enabled_dev_extensions as usize,
        vulkan.nb_enabled_dev_extensions,
        (&vulkan.device_features as *const vulkan_ffi::VkPhysicalDeviceFeatures2) as usize,
        vulkan_queue_flags(vulkan),
        queues,
    ))
}

#[cfg(not(target_os = "macos"))]
fn vulkan_queue_flags(vulkan: &vulkan_ffi::AVVulkanDeviceContext) -> u32 {
    #[cfg(ffmpeg_vulkan_queue_flags)]
    {
        vulkan.queue_flags
    }
    #[cfg(not(ffmpeg_vulkan_queue_flags))]
    {
        // FFmpeg 8.1 predates internally synchronized queue creation.
        let _ = vulkan;
        0
    }
}

#[cfg(not(target_os = "macos"))]
fn select_decode_queues(
    vulkan: &vulkan_ffi::AVVulkanDeviceContext,
) -> std::result::Result<VulkanDecodeQueues, String> {
    let queue_count =
        usize::try_from(vulkan.nb_qf).map_err(|_| "FFmpeg Vulkan 队列数量无效".to_string())?;
    let queue_families = &vulkan.qf[..queue_count.min(vulkan.qf.len())];
    let graphics = find_queue(queue_families, VK_QUEUE_GRAPHICS_BIT)
        .ok_or_else(|| "FFmpeg Vulkan 设备缺少可供 libplacebo 渲染的 graphics queue".to_string())?;
    let compute = find_queue(queue_families, VK_QUEUE_COMPUTE_BIT);
    let transfer = find_queue(queue_families, VK_QUEUE_TRANSFER_BIT);

    Ok(VulkanDecodeQueues {
        graphics,
        compute,
        transfer,
    })
}

// bindgen represents these C enums as i32 on MSVC and u32 on GNU targets.
#[allow(clippy::unnecessary_cast)]
#[cfg(not(target_os = "macos"))]
fn find_queue(
    queue_families: &[vulkan_ffi::AVVulkanDeviceQueueFamily],
    flag: u32,
) -> Option<VulkanDecodeQueue> {
    queue_families.iter().find_map(|queue| {
        let flags = queue.flags as u32;
        if queue.idx < 0 || queue.num <= 0 || flags & flag == 0 {
            return None;
        }
        Some(VulkanDecodeQueue {
            index: u32::try_from(queue.idx).ok()?,
            count: u32::try_from(queue.num).ok()?,
        })
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn is_vulkan_frame(frame: *const ffi::AVFrame) -> bool {
    unsafe {
        !frame.is_null()
            && (*frame).format == ffi::AVPixelFormat::AV_PIX_FMT_VULKAN as c_int
            && !(*frame).data[0].is_null()
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn vulkan_sw_format(frame: *const ffi::AVFrame) -> Option<c_int> {
    let hw_frames_ctx = unsafe { (*frame).hw_frames_ctx };
    if hw_frames_ctx.is_null() {
        return None;
    }
    let frames = unsafe { (*hw_frames_ctx).data as *const ffi::AVHWFramesContext };
    if frames.is_null() {
        return None;
    }
    Some(unsafe { (*frames).sw_format as c_int })
}

#[cfg(not(target_os = "macos"))]
pub(super) struct VulkanFrameImages {
    pub(super) allocated_size: RenderSize,
    pub(super) usage: u32,
    pub(super) planes: Vec<VulkanVideoPlane>,
}

#[allow(clippy::unnecessary_cast)]
#[cfg(not(target_os = "macos"))]
pub(super) fn vulkan_frame_planes(
    frame: *const ffi::AVFrame,
    raw_format: RawVideoFormat,
) -> std::result::Result<VulkanFrameImages, String> {
    if !is_vulkan_frame(frame) {
        return Err("FFmpeg 帧不是 Vulkan 硬件帧".to_string());
    }
    let vk_frame = unsafe { (*frame).data[0] as *const vulkan_ffi::AVVkFrame };
    if vk_frame.is_null() {
        return Err("FFmpeg Vulkan 帧缺少 AVVkFrame".to_string());
    }
    let hw_frames_ctx = unsafe { (*frame).hw_frames_ctx };
    if hw_frames_ctx.is_null() {
        return Err("FFmpeg Vulkan 帧缺少 hw_frames_ctx".to_string());
    }
    let frames = unsafe { (*hw_frames_ctx).data as *const ffi::AVHWFramesContext };
    if frames.is_null() {
        return Err("FFmpeg Vulkan 帧缺少 AVHWFramesContext".to_string());
    }
    let allocated_size = RenderSize {
        width: u32::try_from(unsafe { (*frames).width })
            .map_err(|_| "FFmpeg Vulkan 帧分配宽度无效".to_string())?,
        height: u32::try_from(unsafe { (*frames).height })
            .map_err(|_| "FFmpeg Vulkan 帧分配高度无效".to_string())?,
    };
    if allocated_size.width == 0 || allocated_size.height == 0 {
        return Err("FFmpeg Vulkan 帧分配尺寸为空".to_string());
    }
    let vk_frames = unsafe { (*frames).hwctx as *const vulkan_ffi::AVVulkanFramesContext };
    if vk_frames.is_null() {
        return Err("FFmpeg Vulkan 帧缺少 AVVulkanFramesContext".to_string());
    }

    let vk_frame = unsafe { &*vk_frame };
    let vk_frames = unsafe { &*vk_frames };
    let mut planes = Vec::new();
    for plane_index in 0..vk_frame.img.len() {
        let image = vk_frame.img[plane_index] as usize;
        if image == 0 {
            continue;
        }
        planes.push(VulkanVideoPlane {
            image,
            format: vk_frames.format[plane_index] as u32,
            layout: vk_frame.layout[plane_index] as u32,
            queue_family: vk_frame.queue_family[plane_index],
            semaphore: vk_frame.sem[plane_index] as usize,
            semaphore_value: vk_frame.sem_value[plane_index],
        });
    }

    if planes.is_empty() {
        return Err("FFmpeg Vulkan 帧缺少可渲染的 VkImage".to_string());
    }
    if planes.len() > raw_format.plane_count() {
        planes.truncate(raw_format.plane_count());
    }
    Ok(VulkanFrameImages {
        allocated_size,
        usage: vk_frames.usage as u32,
        planes,
    })
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use std::{mem, ptr};

    use ffmpeg_sys_next as ffi;

    use super::{
        HardwareDecodeMode, TINY_VULKAN_EXTRA_HW_FRAMES, VK_QUEUE_GRAPHICS_BIT,
        VK_QUEUE_TRANSFER_BIT, VULKAN_DECODED_VIDEO_QUEUE_LIMIT_FRAMES, VulkanDecodeQueue,
        find_queue, parse_vulkan_extra_hw_frames, vulkan_ffi, vulkan_frame_planes,
        vulkan_hwaccel_flags, vulkan_queue_flags,
    };
    use crate::render_host::{RawVideoFormat, RenderSize};

    #[test]
    fn vulkan_frame_images_preserve_each_frames_allocation_extent() {
        // Stack-only descriptors: no FFmpeg/Vulkan ownership or GPU calls.
        let mut vk_frame: vulkan_ffi::AVVkFrame = unsafe { mem::zeroed() };
        vk_frame.img[0] = 1 as _;
        let mut vk_frames: vulkan_ffi::AVVulkanFramesContext = unsafe { mem::zeroed() };
        let mut frames: ffi::AVHWFramesContext = unsafe { mem::zeroed() };
        frames.hwctx = ptr::from_mut(&mut vk_frames).cast();
        let mut frames_ref: ffi::AVBufferRef = unsafe { mem::zeroed() };
        let mut frame: ffi::AVFrame = unsafe { mem::zeroed() };
        frame.format = ffi::AVPixelFormat::AV_PIX_FMT_VULKAN as _;
        frame.width = 1920;
        frame.height = 1080;
        frame.hw_frames_ctx = &mut frames_ref;
        frame.data[0] = ptr::from_mut(&mut vk_frame).cast();

        for (width, height) in [(1920, 1088), (2048, 1152), (1920, 1080)] {
            frames.width = width;
            frames.height = height;
            frames_ref.data = ptr::from_mut(&mut frames).cast();
            frame.hw_frames_ctx = &mut frames_ref;
            let images = vulkan_frame_planes(&frame, RawVideoFormat::Nv12).unwrap();
            assert_eq!(
                images.allocated_size,
                RenderSize {
                    width: width as u32,
                    height: height as u32
                }
            );
            assert_eq!((frame.width, frame.height), (1920, 1080));
        }

        for (width, height) in [(0, 1088), (1920, 0), (-1, 1088), (1920, -1)] {
            frames.width = width;
            frames.height = height;
            frames_ref.data = ptr::from_mut(&mut frames).cast();
            frame.hw_frames_ctx = &mut frames_ref;
            assert!(vulkan_frame_planes(&frame, RawVideoFormat::Nv12).is_err());
        }
    }

    #[test]
    fn hardware_decode_mode_parses_disabled_values() {
        assert_eq!(
            HardwareDecodeMode::parse("off"),
            Some(HardwareDecodeMode::Off)
        );
        assert_eq!(
            HardwareDecodeMode::parse("software"),
            Some(HardwareDecodeMode::Off)
        );
        assert_eq!(
            HardwareDecodeMode::parse("0"),
            Some(HardwareDecodeMode::Off)
        );
    }

    #[test]
    fn hardware_decode_mode_parses_auto_values() {
        assert_eq!(
            HardwareDecodeMode::parse("auto"),
            Some(HardwareDecodeMode::Auto)
        );
        assert_eq!(
            HardwareDecodeMode::parse("on"),
            Some(HardwareDecodeMode::Auto)
        );
    }

    #[test]
    fn hardware_decode_mode_parses_force_vulkan_values() {
        assert_eq!(
            HardwareDecodeMode::parse("vulkan"),
            Some(HardwareDecodeMode::ForceVulkan)
        );
        assert_eq!(
            HardwareDecodeMode::parse("force-vulkan"),
            Some(HardwareDecodeMode::ForceVulkan)
        );
    }

    #[test]
    fn hardware_decode_mode_rejects_unknown_values() {
        assert_eq!(HardwareDecodeMode::parse("unsupported"), None);
    }

    #[test]
    fn hardware_decode_mode_selects_explicit_vaapi_without_software_fallback() {
        for value in [
            "vaapi",
            "force-vaapi",
            "vaapi-force",
            "vaapi-copy",
            " VAAPI ",
        ] {
            assert_eq!(
                HardwareDecodeMode::parse(value),
                Some(HardwareDecodeMode::ForceVaapi)
            );
        }
        assert!(HardwareDecodeMode::ForceVaapi.should_try_hardware());
        assert!(!HardwareDecodeMode::ForceVaapi.allows_fallback());
        assert!(HardwareDecodeMode::ForceVaapiVulkan.should_try_hardware());
        assert!(HardwareDecodeMode::ForceVaapiVulkan.uses_vaapi());
        assert!(!HardwareDecodeMode::ForceVaapiVulkan.allows_fallback());
    }

    #[test]
    fn hardware_decode_mode_fallback_policy_matches_mode() {
        assert!(!HardwareDecodeMode::Off.should_try_hardware());
        assert!(HardwareDecodeMode::Auto.should_try_hardware());
        assert!(HardwareDecodeMode::Auto.allows_fallback());
        assert!(HardwareDecodeMode::AutoWithCopyback.should_try_hardware());
        assert!(HardwareDecodeMode::AutoWithCopyback.allows_fallback());
        assert!(HardwareDecodeMode::ForceVulkan.should_try_hardware());
        assert!(!HardwareDecodeMode::ForceVulkan.allows_fallback());
    }

    #[test]
    fn vulkan_decode_uses_mpv_direct_output_flags() {
        let existing = 1 << 8;
        let flags = vulkan_hwaccel_flags(existing);

        assert_ne!(flags & ffmpeg_sys_next::AV_HWACCEL_FLAG_IGNORE_LEVEL, 0);
        assert_ne!(flags & ffmpeg_sys_next::AV_HWACCEL_FLAG_UNSAFE_OUTPUT, 0);
        assert_ne!(flags & existing, 0);
    }

    #[test]
    fn vulkan_surface_reserve_covers_tiny_async_output_ownership() {
        assert_eq!(TINY_VULKAN_EXTRA_HW_FRAMES, 48);
        assert_eq!(
            TINY_VULKAN_EXTRA_HW_FRAMES as usize,
            VULKAN_DECODED_VIDEO_QUEUE_LIMIT_FRAMES
        );
    }

    #[test]
    fn vulkan_surface_reserve_override_is_bounded() {
        assert_eq!(parse_vulkan_extra_hw_frames("auto"), Some(None));
        assert_eq!(parse_vulkan_extra_hw_frames("6"), Some(Some(6)));
        assert_eq!(parse_vulkan_extra_hw_frames("48"), Some(Some(48)));
        assert_eq!(parse_vulkan_extra_hw_frames("64"), Some(Some(64)));
        assert_eq!(parse_vulkan_extra_hw_frames("5"), None);
        assert_eq!(parse_vulkan_extra_hw_frames("65"), None);
    }

    #[test]
    fn queue_selection_prefers_matching_capability() {
        let queues = [
            vulkan_ffi::AVVulkanDeviceQueueFamily {
                idx: 2,
                num: 1,
                flags: VK_QUEUE_TRANSFER_BIT as _,
                video_caps: 0 as _,
            },
            vulkan_ffi::AVVulkanDeviceQueueFamily {
                idx: 4,
                num: 2,
                flags: VK_QUEUE_GRAPHICS_BIT as _,
                video_caps: 0 as _,
            },
        ];

        assert_eq!(
            find_queue(&queues, VK_QUEUE_GRAPHICS_BIT),
            Some(VulkanDecodeQueue { index: 4, count: 2 })
        );
    }

    #[test]
    fn queue_creation_flags_are_independent_of_queue_capabilities() {
        let mut vulkan: vulkan_ffi::AVVulkanDeviceContext = unsafe { mem::zeroed() };
        vulkan.qf[0].flags = VK_QUEUE_GRAPHICS_BIT as _;
        assert_eq!(vulkan_queue_flags(&vulkan), 0);

        #[cfg(ffmpeg_vulkan_queue_flags)]
        {
            // VK_DEVICE_QUEUE_CREATE_INTERNALLY_SYNCHRONIZED_BIT_KHR
            vulkan.queue_flags = 0x4;
            assert_eq!(vulkan_queue_flags(&vulkan), 0x4);
        }
    }
}
