use std::{fmt, sync::Arc};

use ffmpeg_sys_next as ffmpeg_ffi;

use super::{
    FfmpegAvBufferRef, FfmpegFrameRef, FrameColor, FrameDynamicMetadata, RawVideoChromaSite,
    RawVideoFormat, RawVideoRange, RenderSize,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanVideoFrame {
    pub frame: FfmpegFrameRef,
    pub device: Arc<VulkanDecodeDevice>,
    pub format: RawVideoFormat,
    pub source: VulkanFrameSource,
    /// AVHWFramesContext allocation extent; the visible frame may be smaller.
    pub allocated_size: RenderSize,
    pub usage: u32,
    pub color: FrameColor,
    pub range: RawVideoRange,
    pub chroma_site: RawVideoChromaSite,
    pub metadata: Option<FrameDynamicMetadata>,
    pub planes: Vec<VulkanVideoPlane>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VulkanFrameSource {
    DecoderPool,
    /// VkImages exist only as long as this mapped AVFrame, retaining its VA surface.
    VaapiMapping,
}

impl VulkanFrameSource {
    pub fn cache_textures(self) -> bool {
        self == Self::DecoderPool
    }

    pub fn allows_download_fallback(self) -> bool {
        self == Self::DecoderPool
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanVideoPlane {
    pub image: usize,
    pub format: u32,
    pub layout: u32,
    pub queue_family: u32,
    pub semaphore: usize,
    pub semaphore_value: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanDecodeDevice {
    pub(in crate::render_host) device_ref: FfmpegAvBufferRef,
    pub instance: usize,
    pub get_proc_addr: usize,
    pub physical_device: usize,
    pub device: usize,
    pub extensions: usize,
    pub num_extensions: i32,
    pub features: usize,
    /// VkDeviceQueueCreateFlags, distinct from queue capability flags.
    pub queue_flags: u32,
    pub queues: VulkanDecodeQueues,
}

impl VulkanDecodeDevice {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device_ref: FfmpegAvBufferRef,
        instance: usize,
        get_proc_addr: usize,
        physical_device: usize,
        device: usize,
        extensions: usize,
        num_extensions: i32,
        features: usize,
        queue_flags: u32,
        queues: VulkanDecodeQueues,
    ) -> Self {
        Self {
            device_ref,
            instance,
            get_proc_addr,
            physical_device,
            device,
            extensions,
            num_extensions,
            features,
            queue_flags,
            queues,
        }
    }

    pub fn key(&self) -> usize {
        self.device
    }

    pub fn device_ref(&self) -> *mut ffmpeg_ffi::AVBufferRef {
        self.device_ref.as_ptr()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VulkanDecodeQueues {
    pub graphics: VulkanDecodeQueue,
    pub compute: Option<VulkanDecodeQueue>,
    pub transfer: Option<VulkanDecodeQueue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VulkanDecodeQueue {
    pub index: u32,
    pub count: u32,
}

impl fmt::Display for VulkanDecodeQueue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.index, self.count)
    }
}
