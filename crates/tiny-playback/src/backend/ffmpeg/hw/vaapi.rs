use ffmpeg_sys_next as ffi;

#[cfg(target_os = "linux")]
use super::ffmpeg_error;
use crate::backend::ffmpeg::AvFrame;

#[cfg(target_os = "linux")]
mod direct_read;
#[cfg(target_os = "linux")]
pub(super) mod vulkan;

#[cfg(any(target_os = "linux", all(test, not(target_os = "macos"))))]
fn supports_vaapi(codec: *const ffi::AVCodec) -> bool {
    super::supports_hw_config(
        codec,
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
    )
}

pub(in crate::backend::ffmpeg) fn find_vaapi_decoder(
    preferred: *const ffi::AVCodec,
) -> Result<*const ffi::AVCodec, String> {
    super::find_hardware_decoder(preferred, super::HardwareDecodeMode::ForceVaapi)
}

#[cfg(target_os = "linux")]
pub(super) fn create_device(
    codec: *const ffi::AVCodec,
) -> Result<crate::render_host::FfmpegAvBufferRef, String> {
    use std::{env, ffi::CString};

    let device = env::var_os("TINY_VAAPI_DEVICE")
        .filter(|value| !value.is_empty())
        .map(|value| CString::new(value.as_encoded_bytes()))
        .transpose()
        .map_err(|_| "TINY_VAAPI_DEVICE 包含无效的设备路径".to_string())?;
    create_device_on(codec, device.as_deref())
}

#[cfg(target_os = "linux")]
pub(super) fn create_device_on(
    codec: *const ffi::AVCodec,
    device: Option<&std::ffi::CStr>,
) -> Result<crate::render_host::FfmpegAvBufferRef, String> {
    use std::ptr;

    use crate::render_host::FfmpegAvBufferRef;

    if !supports_vaapi(codec) {
        return Err("FFmpeg 解码器不支持 VA-API 硬件帧输出".to_string());
    }
    let mut device_ref = ptr::null_mut();
    let result = unsafe {
        ffi::av_hwdevice_ctx_create(
            &mut device_ref,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            device.map_or(ptr::null(), |value| value.as_ptr()),
            ptr::null_mut(),
            0,
        )
    };
    if result < 0 {
        unsafe { ffi::av_buffer_unref(&mut device_ref) };
        return Err(format!(
            "FFmpeg 创建 VA-API 硬解设备失败：code={result}, error={}；请检查 VA-API 驱动、DRM render node 访问权限及 TINY_VAAPI_DEVICE",
            ffmpeg_error(result)
        ));
    }
    let device = FfmpegAvBufferRef::new_ref(device_ref).map_err(|error| error.to_string());
    unsafe { ffi::av_buffer_unref(&mut device_ref) };
    device
}

pub(in crate::backend::ffmpeg) fn download_vaapi_frame(
    frame: *const ffi::AVFrame,
    #[cfg(target_os = "linux")] upload: Option<&crate::libplacebo::mapped_upload::UploadLink>,
) -> Result<AvFrame, String> {
    download_frame_with(frame, |destination, source| unsafe {
        #[cfg(target_os = "linux")]
        {
            let pooled = upload.is_some_and(|link| link.prepare(destination, source));
            if std::env::var_os("TINY_PLAYER_VAAPI_DIRECT_READ").as_deref() == Some("1".as_ref())
                && direct_read::try_read(destination, source)
            {
                return 0;
            }
            if pooled {
                let format = (*destination).format;
                let result = ffi::av_hwframe_transfer_data(destination, source, 0);
                if result >= 0 {
                    return result;
                }
                // A driver may reject the supplied layout. Retry the regular
                // FFmpeg allocation without changing the requested bit depth.
                ffi::av_frame_unref(destination);
                (*destination).format = format;
            }
        }
        ffi::av_hwframe_transfer_data(destination, source, 0)
    })
}

fn download_frame_with(
    frame: *const ffi::AVFrame,
    transfer: impl FnOnce(*mut ffi::AVFrame, *const ffi::AVFrame) -> i32,
) -> Result<AvFrame, String> {
    if frame.is_null() || unsafe { (*frame).format } != ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32
    {
        return Err("FFmpeg 帧不是 VA-API 硬件帧".to_string());
    }
    super::transfer::download(frame, "VA-API", transfer).map(|(frame, _)| frame)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests;
