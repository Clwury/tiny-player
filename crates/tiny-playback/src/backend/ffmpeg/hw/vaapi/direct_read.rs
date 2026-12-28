//! Short-lived CPU mappings of VA-API surfaces. Never enqueue a mapped surface.
use super::{AvFrame, ffi};
use ffi::AVPixelFormat::{AV_PIX_FMT_NV12, AV_PIX_FMT_P010LE};

const FLAGS: i32 = ffi::AV_HWFRAME_MAP_READ as i32 | ffi::AV_HWFRAME_MAP_DIRECT as i32;

// The interleaved chroma plane has two samples per pair of luma columns.
fn layout(format: i32, width: i32, height: i32) -> Option<[(i32, i32); 2]> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let bytes = if format == AV_PIX_FMT_NV12 as i32 {
        1
    } else if format == AV_PIX_FMT_P010LE as i32 {
        2
    } else {
        return None;
    };
    Some([
        (width.checked_mul(bytes)?, height),
        (
            width.checked_add(width % 2)?.checked_mul(bytes)?,
            height / 2 + height % 2,
        ),
    ])
}

fn compatible(
    frame: &ffi::AVFrame,
    source: &ffi::AVFrame,
    format: i32,
    planes: &[(i32, i32); 2],
) -> bool {
    frame.format == format
        && frame.width == source.width
        && frame.height == source.height
        && planes.iter().enumerate().all(|(i, &(width, rows))| {
            let pitch = frame.linesize[i];
            !frame.data[i].is_null()
                && frame.data[i].addr().is_multiple_of(64)
                && pitch >= width
                && pitch % 64 == 0
                && (pitch as isize).checked_mul(rows as isize).is_some()
        })
}

/// SAFETY: source is a live VA-API frame with a validated frames context.
/// Destination has its software format and is either empty or a fresh, writable
/// upload slot sized for this surface. Neither is shared with the new mapping.
pub(super) unsafe fn try_read(dst: *mut ffi::AVFrame, src: *const ffi::AVFrame) -> bool {
    let source = unsafe { &*src };
    let format = unsafe { (*dst).format };
    let Some(planes) = layout(format, source.width, source.height) else {
        return false;
    };
    let Ok(mut mapping) = AvFrame::new() else {
        return false;
    };
    let mapped = mapping.as_mut_ptr();
    unsafe { (*mapped).format = format };
    // Drivers need not support a direct map, even when copyback works. Do
    // not try an implicit copy here: let the normal transfer path handle it.
    if unsafe { ffi::av_hwframe_map(mapped, src, FLAGS) } < 0 {
        return false;
    }
    let mapped = unsafe { &*mapped };
    if !compatible(mapped, source, format, &planes) {
        return false;
    }
    let allocate = unsafe { (*dst).buf[0].is_null() };
    if allocate {
        unsafe {
            (*dst).width = source.width;
            (*dst).height = source.height;
        }
    }
    if (allocate && unsafe { ffi::av_frame_get_buffer(dst, 64) } < 0)
        || !compatible(unsafe { &*dst }, source, format, &planes)
    {
        if allocate {
            unsafe {
                ffi::av_frame_unref(dst);
                (*dst).format = format;
            }
        }
        return false;
    }
    // Both layouts have been validated before the first write. A hardware
    // mapping need not have separate AVBufferRefs for its planes. FFmpeg
    // guarantees their lifetime only while `mapping` is held here.
    for (i, (width, rows)) in planes.into_iter().enumerate() {
        unsafe {
            ffi::av_image_copy_plane_uc_from(
                (*dst).data[i],
                (*dst).linesize[i] as isize,
                mapped.data[i],
                mapped.linesize[i] as isize,
                width as isize,
                rows,
            );
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_read_counts_interleaved_chroma_and_rejects_invalid_geometry() {
        let nv12 = AV_PIX_FMT_NV12 as i32;
        let p010 = AV_PIX_FMT_P010LE as i32;
        assert_eq!(layout(nv12, 65, 33), Some([(65, 33), (66, 17)]));
        assert_eq!(layout(p010, 65, 33), Some([(130, 33), (132, 17)]));
        assert_eq!(layout(p010, 320, 180), Some([(640, 180), (640, 90)]));
        assert!(layout(nv12, i32::MAX, 33).is_none());
        assert!(layout(p010, i32::MAX / 2, 33).is_none());
        assert!(layout(nv12, 0, 1).is_none());
        assert!(layout(nv12, 1, -1).is_none());
        assert!(layout(ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as i32, 64, 64).is_none());
    }

    #[test]
    fn direct_read_requires_matching_format_geometry_and_both_aligned_planes() {
        let mut source = AvFrame::new().unwrap();
        let mut frame = AvFrame::new().unwrap();
        let source = unsafe { &mut *source.as_mut_ptr() };
        let frame = unsafe { &mut *frame.as_mut_ptr() };
        source.width = 65;
        source.height = 33;
        frame.width = source.width;
        frame.height = source.height;
        let format = AV_PIX_FMT_P010LE as i32;
        frame.format = format;
        #[repr(align(64))]
        struct Aligned([u8; 192 * 50]);
        let mut pixels = Aligned([0; 192 * 50]);
        frame.linesize[..2].fill(192);
        frame.data[0] = pixels.0.as_mut_ptr();
        frame.data[1] = pixels.0[192 * 33..].as_mut_ptr();
        let planes = layout(format, source.width, source.height).unwrap();
        let valid = |f: &ffi::AVFrame| compatible(f, source, format, &planes);
        assert!(valid(frame));
        frame.format = AV_PIX_FMT_NV12 as i32;
        assert!(!valid(frame));
        frame.format = format;
        frame.height -= 1;
        assert!(!valid(frame));
        frame.height += 1;
        let pitch = frame.linesize[1];
        for bad in [-192, 0, 128, 133] {
            frame.linesize[1] = bad;
            assert!(!valid(frame));
        }
        frame.linesize[1] = pitch;
        frame.data[0] = frame.data[0].wrapping_add(1);
        assert!(!valid(frame));
        frame.data[0] = frame.data[0].wrapping_sub(1);
        frame.data[1] = std::ptr::null_mut();
        assert!(!valid(frame));
    }
}
