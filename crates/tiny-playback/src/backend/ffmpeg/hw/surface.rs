//! Count decoded surfaces held outside the codec, across AVFrame clones and all
//! asynchronous queues. The lease is on the output frame, never the codec DPB.
use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use ffmpeg_sys_next as ffi;

pub(super) fn track_surface(
    frame: *mut ffi::AVFrame,
    counter: &Arc<AtomicUsize>,
) -> Result<(), String> {
    let slot = unsafe { (*frame).buf.iter_mut().find(|buffer| buffer.is_null()) }
        .ok_or("硬件帧没有可用的 surface 计数引用槽")?;
    // av_frame_ref copies every buf slot. FFmpeg calls release_surface exactly
    // once, when the last consumer drops its reference, even after a seek.
    let owner = Arc::into_raw(Arc::clone(counter));
    let reference = unsafe {
        ffi::av_buffer_create(
            ptr::null_mut(),
            0,
            Some(release_surface),
            owner.cast_mut().cast(),
            0,
        )
    };
    if reference.is_null() {
        unsafe { drop(Arc::from_raw(owner)) };
        return Err("FFmpeg 创建硬件帧计数引用失败".to_string());
    }
    counter.fetch_add(1, Ordering::AcqRel);
    *slot = reference;
    Ok(())
}

unsafe extern "C" fn release_surface(opaque: *mut std::ffi::c_void, _: *mut u8) {
    let counter = unsafe { Arc::from_raw(opaque.cast::<AtomicUsize>()) };
    counter.fetch_sub(1, Ordering::AcqRel);
}
