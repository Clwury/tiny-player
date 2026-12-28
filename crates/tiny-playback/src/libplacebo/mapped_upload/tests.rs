use super::*;
use av::AVPixelFormat::{AV_PIX_FMT_NV12, AV_PIX_FMT_P010LE, AV_PIX_FMT_YUV420P};

#[test]
fn mapped_layout_reserves_both_planes_with_aligned_padding() {
    for (format, pitch) in [(AV_PIX_FMT_NV12, 128), (AV_PIX_FMT_P010LE, 192)] {
        let layout = Layout::new(65, 33, format).unwrap();
        assert_eq!(layout.pitch as usize, pitch);
        assert_eq!(layout.chroma, pitch * 33 + 64);
        assert_eq!(layout.size, layout.chroma + pitch * 17 + 64);
        assert_eq!(layout.chroma % 64, 0);
    }
    let layout = Layout::new(3840, 1632, AV_PIX_FMT_NV12).unwrap();
    assert_eq!(128 * MIB / layout.size, 14);
}

#[test]
fn mapped_layout_rejects_invalid_sizes_and_unsupported_formats() {
    assert!(Layout::new(0, 1, AV_PIX_FMT_NV12).is_none());
    assert!(Layout::new(1, -1, AV_PIX_FMT_NV12).is_none());
    assert!(Layout::new(i32::MAX, 1, AV_PIX_FMT_P010LE).is_none());
    assert!(Layout::new(320, 180, AV_PIX_FMT_YUV420P).is_none());
}

#[test]
#[ignore = "requires CPU-visible Vulkan transfer buffers on Linux"]
fn mapped_upload_honors_ffmpeg_refs_budget_and_renderer_lifetime() {
    let mut mapper = LibplaceboToneMapper::new().unwrap();
    let layout = Layout::new(320, 192, AV_PIX_FMT_P010LE).unwrap();
    let pool = Arc::new(UploadPool {
        context: mapper._context.clone(),
        budget: layout.size,
        slots: Mutex::default(),
    });
    mapper.upload_pool = Some(pool.clone());
    let link = UploadLink::default();
    mapper.publish_upload_pool(&link);
    let buffer = pool.take(layout).unwrap();
    let original = buffer.buf;
    assert!(pool.take(layout).is_none());
    let mut frame = unsafe { av::av_frame_alloc() };
    assert!(!frame.is_null());
    unsafe {
        (*frame).format = AV_PIX_FMT_P010LE as i32;
        (*frame).width = 320;
        (*frame).height = 180;
        assert!(UploadLink::attach(&mut *frame, buffer));
        (*frame).data[0].write_bytes(0x3a, layout.size);
        let planes = RawVideoPlanes::Copyback {
            frame: crate::render_host::FfmpegFrameRef::new_ref(frame).unwrap(),
            plane_count: 2,
        };
        av::av_frame_free(&mut frame);
        assert!(pool.take(layout).is_none());
        let mut plane: ffi::pl_plane_data = mem::zeroed();
        let (pixels, stride) = planes.plane(1);
        plane.row_stride = stride;
        plane.pixels = pixels.cast();
        let other = LibplaceboToneMapper::new().unwrap();
        other.use_mapped_plane(&planes, 1, &mut plane);
        assert!(plane.buf.is_null());
        mapper.use_mapped_plane(&planes, 1, &mut plane);
        assert_eq!(plane.buf, original);
        assert_eq!(plane.buf_offset, layout.chroma);
        assert!(plane.pixels.is_null());
        drop(planes);
        let again = pool.take(layout).unwrap();
        assert_eq!(again.buf, original);
        drop(mapper);
        drop(pool);
        assert!(link.0.lock().unwrap().upgrade().is_none());
        assert_eq!(*(*again.buf).data, 0x3a);
    }
}
