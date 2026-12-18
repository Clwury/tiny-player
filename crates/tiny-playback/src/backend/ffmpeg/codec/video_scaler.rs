use super::*;

// swscale accepts the same plane layout for legacy JPEG formats. Supply their
// range separately so it can also change between frames with the same layout.
#[cfg(target_os = "macos")]
fn sdr_layout(format: ffi::AVPixelFormat) -> ffi::AVPixelFormat {
    use ffi::AVPixelFormat::*;
    match format {
        AV_PIX_FMT_YUVJ420P => AV_PIX_FMT_YUV420P,
        AV_PIX_FMT_YUVJ422P => AV_PIX_FMT_YUV422P,
        AV_PIX_FMT_YUVJ444P => AV_PIX_FMT_YUV444P,
        AV_PIX_FMT_YUVJ440P => AV_PIX_FMT_YUV440P,
        AV_PIX_FMT_YUVJ411P => AV_PIX_FMT_YUV411P,
        other => other,
    }
}

impl VideoScaler {
    pub(in super::super) fn new_for_frame(
        frame: *const ffi::AVFrame,
        size: RenderSize,
    ) -> std::result::Result<Self, String> {
        let src_format = unsafe { mem::transmute::<c_int, ffi::AVPixelFormat>((*frame).format) };
        Self::new_with_format(size, src_format)
    }

    fn new_with_format(
        size: RenderSize,
        src_format: ffi::AVPixelFormat,
    ) -> std::result::Result<Self, String> {
        let ptr = unsafe {
            ffi::sws_getContext(
                i32::try_from(size.width).map_err(|_| "视频宽度过大".to_string())?,
                i32::try_from(size.height).map_err(|_| "视频高度过大".to_string())?,
                #[cfg(target_os = "macos")]
                sdr_layout(src_format),
                #[cfg(not(target_os = "macos"))]
                src_format,
                i32::try_from(size.width).map_err(|_| "视频宽度过大".to_string())?,
                i32::try_from(size.height).map_err(|_| "视频高度过大".to_string())?,
                ffi::AVPixelFormat::AV_PIX_FMT_BGRA,
                ffi::SwsFlags::SWS_BILINEAR as c_int,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if ptr.is_null() {
            return Err("FFmpeg 创建视频色彩转换器失败".to_string());
        }
        Ok(Self {
            ptr,
            size,
            src_format,
            #[cfg(target_os = "macos")]
            colorspace: None,
        })
    }

    #[cfg(target_os = "macos")]
    fn configure_sdr(&mut self, frame: *const ffi::AVFrame) -> Result<(), String> {
        let source = unsafe { &*frame };
        let matrix = super::super::video::sdr_matrix(source);
        // Preserve the legacy full-range YUVJ formats when the stream has no tag.
        let full_range = source.color_range == ffi::AVColorRange::AVCOL_RANGE_JPEG
            || (source.color_range == ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED
                && sdr_layout(self.src_format) != self.src_format);
        let range = c_int::from(full_range);
        if self.colorspace != Some((matrix, range)) {
            let coeffs = unsafe { ffi::sws_getCoefficients(matrix) };
            let result = unsafe {
                ffi::sws_setColorspaceDetails(
                    self.ptr,
                    coeffs,
                    range,
                    coeffs,
                    1,
                    0,
                    1 << 16,
                    1 << 16,
                )
            };
            if result < 0 {
                return Err(format!(
                    "FFmpeg 配置 SDR 色彩转换失败：{}",
                    ffmpeg_error(result)
                ));
            }
            self.colorspace = Some((matrix, range));
        }
        Ok(())
    }

    pub(in super::super) fn convert(
        &mut self,
        frame: *mut ffi::AVFrame,
        buffer_pool: &FrameBufferPool,
    ) -> std::result::Result<PooledBytes, String> {
        let size = frame_size(frame).unwrap_or(self.size);
        if size != self.size || unsafe { (*frame).format } != self.src_format as c_int {
            *self = Self::new_for_frame(frame, size)?;
        }
        #[cfg(target_os = "macos")]
        self.configure_sdr(frame)?;

        let len = video_frame_len(size)?;
        let mut pixels = buffer_pool.rent(len);
        pixels.resize(len, 0);
        let mut dst_data = [ptr::null_mut(); 4];
        let mut dst_linesize = [0; 4];
        dst_data[0] = pixels.as_mut_ptr();
        dst_linesize[0] = i32::try_from(size.width)
            .ok()
            .and_then(|width| width.checked_mul(4))
            .ok_or_else(|| "视频帧 stride 过大".to_string())?;

        let height = i32::try_from(size.height).map_err(|_| "视频高度过大".to_string())?;
        let scaled = unsafe {
            ffi::sws_scale(
                self.ptr,
                (*frame).data.as_ptr() as *const *const u8,
                (*frame).linesize.as_ptr(),
                0,
                height,
                dst_data.as_mut_ptr(),
                dst_linesize.as_mut_ptr(),
            )
        };
        if scaled != height {
            return Err("FFmpeg 转换视频帧失败".to_string());
        }
        Ok(pixels)
    }
}
