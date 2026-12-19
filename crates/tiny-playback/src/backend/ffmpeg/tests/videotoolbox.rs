use std::{
    thread,
    time::{Duration, Instant},
};

use ffmpeg_sys_next as ffi;

use super::super::{AvFrame, VideoScaler};
use crate::{
    BackendControl, BackendEventKind, BackendLoadRequest, FfmpegBackend, HardwareDecodeMode,
    PlaybackCacheConfig, PresentedFrame, RenderSize, VideoDestination, VideoPresenter,
    render_host::FrameBufferPool,
};

#[test]
fn sdr_scaler_tracks_range_format_and_resolution_changes() {
    let mut scaler = None;
    let pool = FrameBufferPool::default();
    for (format, width, range, expected) in [
        (
            ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            32,
            ffi::AVColorRange::AVCOL_RANGE_MPEG,
            0,
        ),
        (
            ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            32,
            ffi::AVColorRange::AVCOL_RANGE_JPEG,
            16,
        ),
        (
            ffi::AVPixelFormat::AV_PIX_FMT_YUVJ420P,
            32,
            ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED,
            16,
        ),
        (
            ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            32,
            ffi::AVColorRange::AVCOL_RANGE_JPEG,
            16,
        ),
        (
            ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            64,
            ffi::AVColorRange::AVCOL_RANGE_MPEG,
            0,
        ),
    ] {
        let mut frame = AvFrame::new().unwrap();
        let ptr = frame.as_mut_ptr();
        let size = RenderSize { width, height: 16 };
        unsafe {
            (*ptr).width = width as i32;
            (*ptr).height = 16;
            (*ptr).format = format as i32;
            (*ptr).color_range = range;
            assert_eq!(ffi::av_frame_get_buffer(ptr, 32), 0);
            for i in 0..3 {
                if !(*ptr).data[i].is_null() {
                    let rows = if i == 0 { 16 } else { 8 };
                    (*ptr).data[i].write_bytes(
                        if i == 0 { 16 } else { 128 },
                        (*ptr).linesize[i] as usize * rows,
                    );
                }
            }
        }
        let scaler = scaler.get_or_insert_with(|| VideoScaler::new_for_frame(ptr, size).unwrap());
        let pixels = scaler.convert(ptr, &pool).unwrap();
        assert_eq!(scaler.size, size);
        assert_eq!(pixels.len(), width as usize * 16 * 4);
        assert!(
            pixels[..3].iter().all(|v| v.abs_diff(expected) <= 1),
            "{:?}",
            &pixels[..4]
        );
    }
}

#[test]
#[ignore = "requires access to VideoToolbox and IOSurface"]
fn hdr_delivery_uses_metal_even_when_the_decoder_surface_cannot_be_imported() {
    let mut missing = VideoDestination::core_video();
    missing.missing_iosurface = true;
    for (destination, output, download) in [
        (VideoDestination::core_video(), "Metal native", false),
        (missing, "Metal P010 upload", true),
        (VideoDestination::default(), "CPU BGRA", true),
    ] {
        let mut backend = FfmpegBackend::new().unwrap();
        let mut presenter = VideoPresenter::new(backend.video_output()).unwrap();
        backend
            .load(BackendLoadRequest {
                url: concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/backend/ffmpeg/codec/tests/data/vaapi_hevc10.mkv"
                )
                .into(),
                http_headers: Vec::new(),
                content_length: None,
                start_position_seconds: 0.,
                selected_tracks: Default::default(),
                cache_config: PlaybackCacheConfig {
                    hardware_decode: HardwareDecodeMode::ForceVideoToolbox,
                    ..Default::default()
                },
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let size = RenderSize {
            width: 320,
            height: 180,
        };
        let frame = loop {
            for event in backend.poll_events() {
                if let BackendEventKind::Fatal(error) | BackendEventKind::LoadFailed(error) =
                    event.kind
                {
                    panic!("{output}: {error}");
                }
            }
            if let Some(frame) = presenter.render_frame(size, destination.clone()).unwrap() {
                break frame;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {output}");
            thread::sleep(Duration::from_millis(5));
        };
        let stats = presenter.snapshot().output;
        assert_eq!(stats.last_output, Some(output));
        assert_eq!(stats.last_signal, Some("HDR10 / PQ"));
        assert_eq!(stats.copyback_frames > 0, download);
        assert_eq!(stats.copyback_bytes, stats.copyback_frames * 320 * 180 * 3);
        match frame {
            PresentedFrame::CoreVideo(surface) => {
                assert_eq!(surface.is_native(), !download);
                let (buffer, color) = surface.into_parts();
                assert_eq!(color.label(), "HDR10 / PQ");
                assert_eq!(color.visible, [320, 180]);
                assert_eq!(
                    &objc2_core_video::CVPixelBufferGetPixelFormatType(&buffer).to_be_bytes(),
                    b"x420"
                );
                assert_eq!(stats.bgra_frames, 0);
            }
            PresentedFrame::Bgra(image) => assert_eq!(image.size(), size),
        }
        backend.stop().unwrap();
    }
}

#[test]
#[ignore = "requires access to VideoToolbox and IOSurface"]
fn videotoolbox_render_failure_consumes_only_the_active_candidate() {
    for mode in [
        HardwareDecodeMode::Auto,
        HardwareDecodeMode::AutoWithCopyback,
        HardwareDecodeMode::ForceVideoToolbox,
    ] {
        let mut backend = FfmpegBackend::new().unwrap();
        let mut presenter = VideoPresenter::new(backend.video_output()).unwrap();
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/backend/ffmpeg/codec/tests/data/vaapi_h264_long.mkv"
        );
        backend
            .load(BackendLoadRequest {
                url: path.into(),
                http_headers: vec![],
                content_length: None,
                start_position_seconds: 0.,
                selected_tracks: Default::default(),
                cache_config: PlaybackCacheConfig {
                    hardware_decode: mode,
                    ..Default::default()
                },
            })
            .unwrap();
        let mut next_frame = |backend: &mut FfmpegBackend, fail_transfer: bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut destination = VideoDestination::core_video();
            destination.fail_transfer = fail_transfer;
            while Instant::now() < deadline {
                for event in backend.poll_events() {
                    if let BackendEventKind::Fatal(message)
                    | BackendEventKind::LoadFailed(message) = event.kind
                    {
                        panic!("{mode:?}: {message}");
                    }
                }
                if let Some(frame) = presenter.render_frame(
                    RenderSize {
                        width: 160,
                        height: 90,
                    },
                    destination.clone(),
                )? {
                    // Ignore a surface already in flight when the fault was injected.
                    if !fail_transfer || matches!(frame, PresentedFrame::Bgra(_)) {
                        return anyhow::Ok(frame);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("{mode:?}: timed out")
        };
        assert!(matches!(
            next_frame(&mut backend, false).unwrap(),
            PresentedFrame::CoreVideo(_)
        ));
        let identity = backend.video_output_queue.presentation_identity();
        let result = next_frame(&mut backend, true);
        if mode.allows_fallback() {
            assert!(matches!(result.unwrap(), PresentedFrame::Bgra(_)));
            assert_ne!(backend.video_output_queue.presentation_identity(), identity);
            backend.seek(1.).unwrap();
            assert!(matches!(
                next_frame(&mut backend, false).unwrap(),
                PresentedFrame::Bgra(_)
            ));
            let stats = presenter.snapshot().output;
            assert_eq!(stats.copyback_frames, 0);
            assert_eq!(stats.last_input, Some("Software"));
        } else {
            assert!(result.unwrap_err().to_string().contains("转换 420f 失败"));
            assert_eq!(backend.video_output_queue.presentation_identity(), identity);
        }
        backend.stop().unwrap();
    }
}
