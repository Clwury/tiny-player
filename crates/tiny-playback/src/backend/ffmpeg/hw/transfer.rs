use crate::backend::ffmpeg::{AvFrame, ffmpeg_error, video::ffmpeg_raw_video_format};
use ffmpeg_sys_next as ffi;

pub(in crate::backend::ffmpeg) fn download(
    frame: *const ffi::AVFrame,
    backend: &str,
    transfer: impl FnOnce(*mut ffi::AVFrame, *const ffi::AVFrame) -> i32,
) -> Result<(AvFrame, ffi::AVPixelFormat), String> {
    let frames_ref = unsafe { (*frame).hw_frames_ctx };
    if frames_ref.is_null() || unsafe { (*frames_ref).data.is_null() } {
        return Err(format!("FFmpeg {backend} 帧缺少 hw_frames_ctx"));
    }
    let frames = unsafe { &*((*frames_ref).data as *const ffi::AVHWFramesContext) };
    let format = frames.sw_format;
    if ffmpeg_raw_video_format(format as i32).is_none() {
        return Err(format!("FFmpeg {backend} 回传不支持像素格式 {format:?}"));
    }
    let mut downloaded = AvFrame::new()?;
    // Request the original bit depth explicitly instead of allowing FFmpeg
    // to select the first downloadable format (which could be 8-bit NV12).
    unsafe { (*downloaded.as_mut_ptr()).format = format as i32 };
    let result = transfer(downloaded.as_mut_ptr(), frame);
    if result < 0 {
        return Err(format!(
            "FFmpeg 下载 {backend} 视频帧失败：code={result}, error={}",
            ffmpeg_error(result)
        ));
    }
    if unsafe { (*downloaded.as_mut_ptr()).format } != format as i32 {
        return Err(format!("FFmpeg {backend} 回传改变了视频像素格式"));
    }
    let result = unsafe { ffi::av_frame_copy_props(downloaded.as_mut_ptr(), frame) };
    if result < 0 {
        return Err(format!(
            "FFmpeg 复制 {backend} 视频帧属性失败：{}",
            ffmpeg_error(result)
        ));
    }
    Ok((downloaded, format))
}
