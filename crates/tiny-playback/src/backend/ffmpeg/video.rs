use std::{
    os::raw::c_int,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[cfg(not(target_os = "macos"))]
use crate::ffmpeg_dovi::FfmpegDoviMetadata;
use ffmpeg_sys_next as ffi;
#[cfg(not(target_os = "macos"))]
use std::slice;

use super::{Decoder, VideoScaler, ffmpeg_dovi_metadata_from_frame};
#[cfg(target_os = "macos")]
mod apple_color;
#[cfg(not(target_os = "macos"))]
use super::{is_vulkan_frame, vulkan_frame_planes, vulkan_sw_format};
#[cfg(not(target_os = "macos"))]
use crate::render_host::{
    DmaBufVideoFrame, FrameColor, FrameDynamicMetadata, RawVideoChromaSite, RawVideoFrame,
    RawVideoPlane, RawVideoPlanes, RawVideoRange, VulkanDecodeDevice, VulkanFrameSource,
    VulkanVideoFrame,
};
use crate::{
    dovi::DoviFrameMetadata,
    render_host::{
        DecodedFrame, FfmpegFrameRef, FrameBufferPool, FramePixels, RawVideoFormat, RenderSize,
    },
};

#[derive(Clone)]
pub(super) struct VideoFrameConvertContext {
    size: Option<RenderSize>,
    #[cfg(target_os = "macos")]
    profile5: bool,
    #[cfg(not(target_os = "macos"))]
    vulkan_device: Option<Arc<VulkanDecodeDevice>>,
    #[cfg(not(target_os = "macos"))]
    pub(super) hardware_backend: Option<crate::HardwareDecodeBackend>,
    mapped_surface_counter: Option<Arc<AtomicUsize>>,
}

impl VideoFrameConvertContext {
    pub(super) fn from_decoder(decoder: &Decoder) -> Self {
        Self {
            size: decoder.size().ok(),
            #[cfg(target_os = "macos")]
            profile5: decoder.profile5,
            #[cfg(not(target_os = "macos"))]
            vulkan_device: decoder.vulkan_device(),
            mapped_surface_counter: decoder.mapped_surface_counter(),
            #[cfg(not(target_os = "macos"))]
            hardware_backend: decoder.hardware_decode_backend(),
        }
    }

    #[cfg(test)]
    pub(super) fn new_for_test(size: RenderSize) -> Self {
        Self {
            size: Some(size),
            #[cfg(target_os = "macos")]
            profile5: false,
            #[cfg(not(target_os = "macos"))]
            vulkan_device: None,
            #[cfg(not(target_os = "macos"))]
            hardware_backend: None,
            mapped_surface_counter: None,
        }
    }

    pub(super) fn size(&self) -> Option<RenderSize> {
        self.size
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn vulkan_device(&self) -> Option<Arc<VulkanDecodeDevice>> {
        self.vulkan_device.clone()
    }

    pub(super) fn hardware_surface_pressure(&self) -> bool {
        // Count mapped AVFrames across every queue and the renderer, leaving
        // space for four submitted packets, the DPB and one decoder thread.
        self.mapped_surface_counter
            .as_ref()
            .is_some_and(|counter| counter.load(Ordering::Acquire) >= 8)
    }

    #[cfg(test)]
    pub(super) fn set_mapped_surface_counter_for_test(&mut self, counter: Arc<AtomicUsize>) {
        self.mapped_surface_counter = Some(counter);
    }
}

pub(super) struct VideoFrameConverter {
    scaler: Option<VideoScaler>,
    buffer_pool: FrameBufferPool,
    converted_frame_count: u64,
    #[cfg(target_os = "macos")]
    color: apple_color::ColorState,
}

impl VideoFrameConverter {
    pub(super) fn new(buffer_pool: FrameBufferPool) -> Self {
        Self {
            scaler: None,
            buffer_pool,
            converted_frame_count: 0,
            #[cfg(target_os = "macos")]
            color: Default::default(),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn reset_color(&mut self) {
        self.color = Default::default();
    }

    pub(super) fn convert_with_context(
        &mut self,
        context: &VideoFrameConvertContext,
        frame: *mut ffi::AVFrame,
        dovi_metadata: Option<DoviFrameMetadata>,
    ) -> std::result::Result<DecodedFrame, String> {
        let size = frame_size(frame)
            .or_else(|| self.scaler.as_ref().map(|scaler| scaler.size))
            .or(context.size())
            .ok_or_else(|| "FFmpeg 视频帧缺少有效尺寸".to_string())?;
        let key_frame = unsafe { (*frame).flags & ffi::AV_FRAME_FLAG_KEY != 0 };
        self.converted_frame_count = self.converted_frame_count.saturating_add(1);
        let frame_count = self.converted_frame_count;
        #[cfg(target_os = "macos")]
        {
            let ffmpeg_dovi = ffmpeg_dovi_metadata_from_frame(frame);
            let source = unsafe { &*frame };
            let vt = source.format == ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int;
            let color = self
                .color
                .picture(
                    source,
                    context.profile5,
                    dovi_metadata.as_ref(),
                    ffmpeg_dovi.as_ref(),
                )
                .map_err(|e| {
                    format!(
                        "{}色彩元数据无效：{e:#}",
                        if vt { "VideoToolbox " } else { "" }
                    )
                })?;
            if frame_count == 1 {
                tracing::debug!(?size, matrix = ?source.colorspace, range = ?source.color_range,
                    signal = color.label(), "selected macOS video color conversion");
            }
            if vt || color.hdr() {
                let frame =
                    FfmpegFrameRef::new_ref(frame).map_err(|e| format!("引用视频帧失败：{e}"))?;
                let color = Arc::new(color);
                return Ok(DecodedFrame {
                    size,
                    pts: None,
                    key_frame,
                    pixels: if vt {
                        FramePixels::VideoToolbox { frame, color }
                    } else {
                        FramePixels::SoftwareHdr { frame, color }
                    },
                });
            }
        }
        #[cfg(not(target_os = "macos"))]
        if unsafe { (*frame).format } == ffi::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32 {
            let format = vulkan_sw_format(frame)
                .and_then(ffmpeg_raw_video_format)
                .filter(|format| matches!(format, RawVideoFormat::Nv12 | RawVideoFormat::P010Le))
                .ok_or("VA-API DMA-BUF 帧缺少可识别的软件像素格式")?;
            let device = context
                .vulkan_device()
                .ok_or("VA-API DMA-BUF 帧缺少 Vulkan 渲染设备")?;
            let ffmpeg_dovi = ffmpeg_dovi_metadata_from_frame(frame);
            let dovi_metadata = if ffmpeg_dovi
                .as_ref()
                .is_some_and(FfmpegDoviMetadata::is_profile5)
            {
                None
            } else {
                dovi_metadata
            };
            let color = frame_color(frame, dovi_metadata.as_ref(), ffmpeg_dovi.as_ref());
            let metadata = dynamic_metadata(dovi_metadata, ffmpeg_dovi);
            log_video_frame_color_metadata(
                frame_count,
                "vaapi-vulkan",
                format,
                color,
                frame_range(frame),
                metadata.as_ref(),
            );
            return Ok(DecodedFrame {
                size,
                pts: None,
                key_frame,
                pixels: FramePixels::DmaBufVideo(DmaBufVideoFrame {
                    frame: FfmpegFrameRef::new_ref(frame).map_err(|error| error.to_string())?,
                    device,
                    format,
                    color,
                    range: frame_range(frame),
                    chroma_site: frame_chroma_site(frame),
                    metadata,
                }),
            });
        }
        #[cfg(not(target_os = "macos"))]
        if is_vulkan_frame(frame) {
            let sw_format = vulkan_sw_format(frame)
                .and_then(ffmpeg_raw_video_format)
                .ok_or_else(|| "FFmpeg Vulkan 帧缺少可识别的软件像素格式".to_string())?;
            let vulkan = vulkan_video_frame_from_av_frame_with_device(
                frame,
                context.vulkan_device(),
                sw_format,
                if context.hardware_backend == Some(crate::HardwareDecodeBackend::VaapiVulkan) {
                    VulkanFrameSource::VaapiMapping
                } else {
                    VulkanFrameSource::DecoderPool
                },
                dovi_metadata,
            )?;
            log_video_frame_color_metadata(
                frame_count,
                if vulkan.source == VulkanFrameSource::VaapiMapping {
                    "vaapi-vulkan"
                } else {
                    "vulkan"
                },
                vulkan.format,
                vulkan.color,
                vulkan.range,
                vulkan.metadata.as_ref(),
            );
            return Ok(DecodedFrame {
                size,
                pts: None,
                key_frame,
                pixels: FramePixels::VulkanVideo(vulkan),
            });
        }
        #[cfg(not(target_os = "macos"))]
        if let Some(raw) = raw_video_frame_from_av_frame(
            frame,
            size,
            dovi_metadata,
            &self.buffer_pool,
            context.hardware_backend,
        )? {
            log_video_frame_color_metadata(
                frame_count,
                "raw",
                raw.format,
                raw.color,
                raw.range,
                raw.metadata.as_ref(),
            );
            return Ok(DecodedFrame {
                size,
                pts: None,
                key_frame,
                pixels: FramePixels::RawVideo(raw),
            });
        }

        let scaler = match self.scaler.as_mut() {
            Some(scaler) => scaler,
            None => self.scaler.insert(VideoScaler::new_for_frame(frame, size)?),
        };
        let pixels = scaler.convert(frame, &self.buffer_pool)?;
        if frame_count == 1 {
            tracing::debug!(
                frame_count,
                "converted FFmpeg video frame through software scaler"
            );
        }
        Ok(DecodedFrame {
            size: scaler.size,
            pts: None,
            key_frame,
            pixels: FramePixels::Bgra8(pixels),
        })
    }
}

#[cfg(not(target_os = "macos"))]
fn log_video_frame_color_metadata(
    frame_count: u64,
    path: &'static str,
    format: RawVideoFormat,
    color: FrameColor,
    range: RawVideoRange,
    metadata: Option<&FrameDynamicMetadata>,
) {
    let dovi = metadata.and_then(|metadata| metadata.dolby_vision.as_ref());
    let ffmpeg_dovi = metadata.and_then(|metadata| metadata.ffmpeg_dovi.as_ref());
    let has_metadata = dovi.is_some() || ffmpeg_dovi.is_some();
    let suspicious = (has_metadata && color != FrameColor::DolbyVisionProfile5)
        || (color == FrameColor::DolbyVisionProfile5 && !has_metadata);
    let should_log = frame_count == 1 || suspicious;
    if !should_log {
        return;
    }

    tracing::debug!(
        frame_count,
        path,
        format = ?format,
        color = ?color,
        range = ?range,
        dovi_profile = ?dovi.map(|metadata| metadata.profile),
        dovi_profile5 = ?dovi.map(DoviFrameMetadata::is_profile5),
        dovi_rpu_bytes = ?dovi.map(|metadata| metadata.rpu_payload.len()),
        ffmpeg_dovi_profile5 = ?ffmpeg_dovi.map(FfmpegDoviMetadata::is_profile5),
        "converted FFmpeg video frame color metadata"
    );
}

#[cfg(not(target_os = "macos"))]
pub(super) fn vulkan_video_frame_from_av_frame_with_device(
    frame: *mut ffi::AVFrame,
    device: Option<Arc<VulkanDecodeDevice>>,
    sw_format: RawVideoFormat,
    source: VulkanFrameSource,
    dovi_metadata: Option<DoviFrameMetadata>,
) -> std::result::Result<VulkanVideoFrame, String> {
    let Some(device) = device else {
        return Err("FFmpeg Vulkan 帧缺少解码设备引用".to_string());
    };
    let ffmpeg_dovi = ffmpeg_dovi_metadata_from_frame(frame);
    let dovi_metadata = if ffmpeg_dovi
        .as_ref()
        .is_some_and(FfmpegDoviMetadata::is_profile5)
    {
        None
    } else {
        dovi_metadata
    };
    let color = frame_color(frame, dovi_metadata.as_ref(), ffmpeg_dovi.as_ref());
    let range = frame_range(frame);
    let chroma_site = frame_chroma_site(frame);
    let frame_images = vulkan_frame_planes(frame, sw_format)?;
    let frame_ref = FfmpegFrameRef::new_ref(frame).map_err(|error| error.to_string())?;
    let metadata = dynamic_metadata(dovi_metadata, ffmpeg_dovi);
    let (allocated_size, usage) = match source {
        VulkanFrameSource::DecoderPool => (frame_images.allocated_size, frame_images.usage),
        VulkanFrameSource::VaapiMapping => {
            // FFmpeg's DRM importer creates images at AVFrame.width/height,
            // rather than the potentially padded source pool dimensions.
            let size = frame_size(frame).ok_or("VA-API/Vulkan 映射帧缺少有效尺寸")?;
            // READ mapping creates SAMPLED | TRANSFER_SRC. The derived pool
            // advertises additional usage bits absent from imported images.
            (size, 0x0000_0004 | 0x0000_0001)
        }
    };

    Ok(VulkanVideoFrame {
        frame: frame_ref,
        device,
        format: sw_format,
        source,
        allocated_size,
        usage,
        color,
        range,
        chroma_site,
        metadata,
        planes: frame_images.planes,
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn raw_video_frame_from_av_frame(
    frame: *mut ffi::AVFrame,
    size: RenderSize,
    dovi_metadata: Option<DoviFrameMetadata>,
    buffer_pool: &FrameBufferPool,
    hardware_backend: Option<crate::HardwareDecodeBackend>,
) -> std::result::Result<Option<RawVideoFrame>, String> {
    let Some(format) = ffmpeg_raw_video_format(unsafe { (*frame).format }) else {
        return Ok(None);
    };
    let ffmpeg_dovi = ffmpeg_dovi_metadata_from_frame(frame);
    let dovi_metadata = if ffmpeg_dovi
        .as_ref()
        .is_some_and(FfmpegDoviMetadata::is_profile5)
    {
        None
    } else {
        dovi_metadata
    };
    let color = frame_color(frame, dovi_metadata.as_ref(), ffmpeg_dovi.as_ref());
    let range = frame_range(frame);
    let chroma_site = frame_chroma_site(frame);
    // Retain only independent VA-API downloads. Software decoders may need
    // their own frame pools back before the presentation queue drains.
    let planes = if hardware_backend == Some(crate::HardwareDecodeBackend::Vaapi)
        && can_share_copyback(frame, format, size)?
    {
        RawVideoPlanes::Copyback {
            frame: FfmpegFrameRef::new_ref(frame).map_err(|error| error.to_string())?,
            plane_count: format.plane_count(),
        }
    } else {
        RawVideoPlanes::Owned(copy_raw_video_planes(frame, format, size, buffer_pool)?)
    };
    let metadata = dynamic_metadata(dovi_metadata, ffmpeg_dovi);

    Ok(Some(RawVideoFrame {
        format,
        color,
        range,
        chroma_site,
        metadata,
        planes,
    }))
}

pub(super) fn ffmpeg_raw_video_format(format: c_int) -> Option<RawVideoFormat> {
    if format == ffi::AVPixelFormat::AV_PIX_FMT_P010LE as c_int {
        Some(RawVideoFormat::P010Le)
    } else if format == ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as c_int {
        Some(RawVideoFormat::I42010Le)
    } else if format == ffi::AVPixelFormat::AV_PIX_FMT_NV12 as c_int {
        Some(RawVideoFormat::Nv12)
    } else if format == ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as c_int {
        Some(RawVideoFormat::I420)
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
fn can_share_copyback(
    frame: *mut ffi::AVFrame,
    format: RawVideoFormat,
    size: RenderSize,
) -> Result<bool, String> {
    let source = unsafe { &*frame };
    if !source.hw_frames_ctx.is_null() || source.buf[0].is_null() {
        return Ok(false);
    }
    let mut share = true;
    for index in 0..format.plane_count() {
        let layout = format
            .plane_layout(size, index)
            .map_err(|e| e.to_string())?;
        let stride =
            usize::try_from(source.linesize[index]).map_err(|_| "FFmpeg raw 视频帧 stride 无效")?;
        if stride < layout.row_len {
            return Err("FFmpeg raw 视频帧 stride 小于行宽".to_string());
        }
        // A visible plane may start inside a padded or shared allocation.
        // Check its last visible byte even when we have to repack the rows.
        let buffer = unsafe { ffi::av_frame_get_plane_buffer(frame, index as c_int).as_ref() }
            .ok_or("FFmpeg 回传帧缺少平面缓冲区")?;
        let end = source.data[index]
            .addr()
            .checked_sub(buffer.data.addr())
            .and_then(|offset| offset.checked_add(stride.checked_mul(layout.height as usize - 1)?))
            .and_then(|last| last.checked_add(layout.row_len));
        if end.is_none_or(|end| end > buffer.size) {
            return Err("FFmpeg 回传帧平面超出缓冲区".to_string());
        }
        // libplacebo requires row strides in whole pixels.
        share &= stride.is_multiple_of(layout.pixel_stride);
    }
    Ok(share)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn copy_raw_video_planes(
    frame: *mut ffi::AVFrame,
    format: RawVideoFormat,
    size: RenderSize,
    buffer_pool: &FrameBufferPool,
) -> std::result::Result<Vec<RawVideoPlane>, String> {
    let mut planes = Vec::with_capacity(format.plane_count());
    for plane_index in 0..format.plane_count() {
        let layout = format
            .plane_layout(size, plane_index)
            .map_err(|error| error.to_string())?;
        let data = unsafe { (*frame).data[plane_index] };
        if data.is_null() {
            return Err("FFmpeg raw 视频帧缺少平面数据".to_string());
        }
        let stride = unsafe { (*frame).linesize[plane_index] };
        if stride <= 0 {
            return Err("FFmpeg raw 视频帧 stride 无效".to_string());
        }
        let stride =
            usize::try_from(stride).map_err(|_| "FFmpeg raw 视频帧 stride 无效".to_string())?;
        if stride < layout.row_len {
            return Err("FFmpeg raw 视频帧 stride 小于行宽".to_string());
        }
        let height = usize::try_from(layout.height).map_err(|_| "视频帧过高".to_string())?;
        let len = layout
            .row_len
            .checked_mul(height)
            .ok_or_else(|| "视频帧平面过大".to_string())?;
        let mut plane = buffer_pool.rent(len);
        for row in 0..height {
            let row_start = row
                .checked_mul(stride)
                .ok_or_else(|| "视频帧平面过大".to_string())?;
            let row_data = unsafe { slice::from_raw_parts(data.add(row_start), layout.row_len) };
            plane.extend_from_slice(row_data);
        }
        planes.push(RawVideoPlane {
            data: plane,
            stride: layout.row_len,
        });
    }
    Ok(planes)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn frame_color(
    frame: *mut ffi::AVFrame,
    dovi_metadata: Option<&DoviFrameMetadata>,
    ffmpeg_dovi: Option<&FfmpegDoviMetadata>,
) -> FrameColor {
    if dovi_metadata.is_some_and(DoviFrameMetadata::is_profile5) {
        return FrameColor::DolbyVisionProfile5;
    }
    if ffmpeg_dovi.is_some_and(FfmpegDoviMetadata::is_profile5) {
        return FrameColor::DolbyVisionProfile5;
    }

    let (primaries, transfer) = unsafe { ((*frame).color_primaries, (*frame).color_trc) };
    let is_bt2020 = matches!(
        primaries,
        ffi::AVColorPrimaries::AVCOL_PRI_BT2020 | ffi::AVColorPrimaries::AVCOL_PRI_SMPTE432
    );
    let is_hdr_transfer = matches!(
        transfer,
        ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084
            | ffi::AVColorTransferCharacteristic::AVCOL_TRC_ARIB_STD_B67
    );
    if is_bt2020 && is_hdr_transfer {
        FrameColor::Hdr10Bt2020
    } else {
        FrameColor::Sdr
    }
}

#[cfg(not(target_os = "macos"))]
fn dynamic_metadata(
    dolby_vision: Option<DoviFrameMetadata>,
    ffmpeg_dovi: Option<FfmpegDoviMetadata>,
) -> Option<FrameDynamicMetadata> {
    if dolby_vision.is_none() && ffmpeg_dovi.is_none() {
        return None;
    }
    Some(FrameDynamicMetadata {
        dolby_vision,
        ffmpeg_dovi,
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn frame_range(frame: *mut ffi::AVFrame) -> RawVideoRange {
    match unsafe { (*frame).color_range } {
        ffi::AVColorRange::AVCOL_RANGE_MPEG => RawVideoRange::Limited,
        ffi::AVColorRange::AVCOL_RANGE_JPEG => RawVideoRange::Full,
        _ => RawVideoRange::Unknown,
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn frame_chroma_site(frame: *mut ffi::AVFrame) -> RawVideoChromaSite {
    match unsafe { (*frame).chroma_location } {
        ffi::AVChromaLocation::AVCHROMA_LOC_LEFT => RawVideoChromaSite::Left,
        ffi::AVChromaLocation::AVCHROMA_LOC_CENTER => RawVideoChromaSite::Center,
        ffi::AVChromaLocation::AVCHROMA_LOC_TOPLEFT => RawVideoChromaSite::TopLeft,
        ffi::AVChromaLocation::AVCHROMA_LOC_TOP => RawVideoChromaSite::TopCenter,
        _ => RawVideoChromaSite::Unknown,
    }
}

pub(super) fn frame_size(frame: *mut ffi::AVFrame) -> Option<RenderSize> {
    let (width, height) = unsafe { ((*frame).width, (*frame).height) };
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(RenderSize {
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
    })
}

pub(super) fn video_frame_len(size: RenderSize) -> std::result::Result<usize, String> {
    let pixels = size
        .width
        .checked_mul(size.height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "视频帧过大".to_string())?;
    usize::try_from(pixels).map_err(|_| "视频帧过大".to_string())
}

#[cfg(target_os = "macos")]
pub(crate) fn sdr_matrix(source: &ffi::AVFrame) -> c_int {
    use ffi::AVColorSpace::*;
    match source.colorspace {
        AVCOL_SPC_BT709 => ffi::SWS_CS_ITU709,
        AVCOL_SPC_FCC => ffi::SWS_CS_FCC,
        AVCOL_SPC_SMPTE240M => ffi::SWS_CS_SMPTE240M,
        AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => ffi::SWS_CS_ITU601,
        AVCOL_SPC_BT2020_CL | AVCOL_SPC_BT2020_NCL => ffi::SWS_CS_BT2020,
        _ if source.height > 576 || source.width > 1024 => ffi::SWS_CS_ITU709,
        _ => ffi::SWS_CS_ITU601,
    }
}

/// Download only for CPU consumers or when Metal cannot sample an HDR surface.
#[cfg(target_os = "macos")]
#[derive(Default)]
pub(crate) struct VideoToolboxDownload {
    scaler: Option<VideoScaler>,
    pool: FrameBufferPool,
}

#[cfg(target_os = "macos")]
impl VideoToolboxDownload {
    pub(crate) fn download(
        frame: &FfmpegFrameRef,
        full_range: Option<bool>,
        copyback_bytes: &mut Option<u64>,
    ) -> Result<FfmpegFrameRef, String> {
        let (mut cpu, format) =
            super::hw::transfer::download(frame.as_ptr(), "VideoToolbox", |dst, src| unsafe {
                ffi::av_hwframe_transfer_data(dst, src, 0)
            })?;
        let ptr = cpu.as_mut_ptr();
        // transfer::download validated the original software format and the
        // returned pixel format. Count the payload even if scaling later fails.
        let bytes =
            unsafe { ffi::av_image_get_buffer_size(format, (*ptr).width, (*ptr).height, 1) };
        *copyback_bytes = Some(bytes.max(0) as u64);
        // Use the actual CoreVideo range just as direct Metal sampling does.
        // Only the downloaded header is ours to change.
        if let Some(full) = full_range {
            unsafe {
                (*ptr).color_range = if full {
                    ffi::AVColorRange::AVCOL_RANGE_JPEG
                } else {
                    ffi::AVColorRange::AVCOL_RANGE_MPEG
                };
            }
        }
        FfmpegFrameRef::new_ref(ptr).map_err(|e| e.to_string())
    }

    pub(crate) fn bgra(
        &mut self,
        cpu: &FfmpegFrameRef,
        color: &tiny_video_color::VideoColor,
    ) -> Result<crate::BgraImage, String> {
        let ptr = cpu.as_mut_ptr();
        if color.hdr() {
            return hdr_bgra(unsafe { &*ptr }, color);
        }
        let size = frame_size(ptr).ok_or("VideoToolbox 回传帧尺寸无效")?;
        let scaler = match &mut self.scaler {
            Some(scaler) => scaler,
            None => self.scaler.insert(VideoScaler::new_for_frame(ptr, size)?),
        };
        let pixels = scaler.convert(ptr, &self.pool)?;
        crate::BgraImage::new(pixels.into_vec(), size.width, size.height).map_err(|e| e.to_string())
    }
}

/// Only CPU image consumers need HDR tone mapping to SDR BGRA.
#[cfg(target_os = "macos")]
pub(crate) fn hdr_bgra(
    frame: &ffi::AVFrame,
    color: &tiny_video_color::VideoColor,
) -> Result<crate::BgraImage, String> {
    if frame.width <= 0 || frame.height <= 0 {
        return Err("HDR 视频尺寸无效".into());
    }
    let format =
        ffmpeg_raw_video_format(frame.format).ok_or("HDR 回传需要 8 或 10 位 4:2:0 视频")?;
    let size = RenderSize {
        width: frame.width as u32,
        height: frame.height as u32,
    };
    let ten = format.color_depth() == 10;
    let full = frame.color_range == ffi::AVColorRange::AVCOL_RANGE_JPEG;
    let w = size.width as usize;
    let h = size.height as usize;
    let params = color.uniforms(ten, full, [w, h], 1.);
    let mut out = vec![0; video_frame_len(size)?];
    for i in 0..format.plane_count() {
        let layout = format.plane_layout(size, i).map_err(|e| e.to_string())?;
        if frame.data[i].is_null() || (frame.linesize[i].unsigned_abs() as usize) < layout.row_len {
            return Err("HDR 视频平面尺寸不正确".into());
        }
    }
    for (y, row) in out.chunks_exact_mut(w * 4).enumerate() {
        let read = |plane: usize, col: usize| {
            let line = if plane == 0 { y } else { y / 2 };
            // SAFETY: The format and row length were validated above. FFmpeg
            // permits a negative linesize with data pointing at the last row.
            unsafe {
                let start =
                    frame.data[plane].offset(line as isize * frame.linesize[plane] as isize);
                if ten {
                    let code = start.cast::<u16>().add(col).read_unaligned();
                    (code << (16 - format.bit_shift() - 10)) as f32 / 65535.
                } else {
                    *start.add(col) as f32 / 255.
                }
            }
        };
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (cb, cr) = if format.plane_count() == 2 {
                (read(1, x & !1), read(1, (x & !1) + 1))
            } else {
                (read(1, x / 2), read(2, x / 2))
            };
            let [r, g, b] = params
                .rgb([read(0, x), cb, cr], color.dovi.as_deref())
                .map(|v| (v * 255.).round() as u8);
            pixel.copy_from_slice(&[b, g, r, 255]);
        }
    }
    crate::BgraImage::new(out, size.width, size.height).map_err(|e| e.to_string())
}
