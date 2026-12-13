use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
};

use crate::render_host::{DecodedFrame, FramePixels, RawVideoFormat, RawVideoPlanes};
use crate::{BackendControl, BackendLoadRequest, HardwareDecodeMode, PlaybackSeekableCacheMode};

use super::super::{FormatContext, seconds_to_nsecs};
use super::*;

fn video_bytes(width: usize, height: usize) -> Vec<u8> {
    let mut bytes = format!("YUV4MPEG2 W{width} H{height} F10:1 Ip A1:1 C420jpeg\n").into_bytes();
    for frame_index in 0..60_u8 {
        bytes.extend_from_slice(b"FRAME\n");
        bytes.resize(bytes.len() + width * height, 16 + frame_index * 3);
        bytes.resize(bytes.len() + width * height / 2, 128);
    }
    bytes
}

fn video_fixture() -> tempfile::NamedTempFile {
    let mut file = tempfile::Builder::new().suffix(".y4m").tempfile().unwrap();
    file.write_all(&video_bytes(16, 16)).unwrap();
    file.flush().unwrap();
    file
}

fn open_video(
    file: &tempfile::NamedTempFile,
    seekable_cache: PlaybackSeekableCacheMode,
) -> FfmpegBackend {
    let mut backend = FfmpegBackend::new().unwrap();
    backend
        .load(BackendLoadRequest {
            url: file.path().to_str().unwrap().to_string(),
            http_headers: Vec::new(),
            content_length: None,
            start_position_seconds: 0.0,
            selected_tracks: Default::default(),
            cache_config: PlaybackCacheConfig {
                hardware_decode: HardwareDecodeMode::Off,
                demuxer_cache_wait: false,
                seekable_cache,
                ..Default::default()
            },
        })
        .unwrap();
    wait_for_frame(&mut backend, 0.0);
    backend.pause().unwrap();
    backend
}

fn wait_for_frame(backend: &mut FfmpegBackend, position_seconds: f64) -> DecodedFrame {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        for event in backend.poll_events() {
            match event.kind {
                BackendEventKind::LoadFailed(error) | BackendEventKind::Fatal(error) => {
                    panic!("fixture playback failed: {error}");
                }
                _ => {}
            }
        }
        if backend.loaded
            && backend.video_output_queue.snapshot().active_session_id == backend.current_session_id
            && let Some(frame) = backend.video_output_queue.take_frame()
            && frame.pts.unwrap().nsecs >= seconds_to_nsecs(position_seconds)
        {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "no video frame after seeking to {position_seconds}: loaded={}, session={:?}, queue={:?}, cache={:?}",
            backend.loaded,
            backend.current_session_id,
            backend.video_output_queue.snapshot(),
            backend.cache_state
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn assert_target_frame(frame: &DecodedFrame, position_seconds: f64) {
    assert_eq!(frame.pts.unwrap().nsecs, seconds_to_nsecs(position_seconds));
    let FramePixels::RawVideo(raw) = &frame.pixels else {
        panic!("software fixture must produce a raw video frame");
    };
    assert_eq!(raw.format, RawVideoFormat::I420);
    let RawVideoPlanes::Owned(planes) = &raw.planes;
    let expected_luma = 16 + (position_seconds * 10.0).round() as u8 * 3;
    assert_eq!(planes[0].data[0], expected_luma);
    assert_eq!(planes[1].data[0], 128);
    assert_eq!(planes[2].data[0], 128);
}

fn assert_remains_paused(backend: &mut FfmpegBackend, position_seconds: f64) {
    thread::sleep(Duration::from_millis(100));
    assert!(
        backend
            .poll_events()
            .iter()
            .all(|event| !matches!(event.kind, BackendEventKind::PlaybackEnded)),
        "paused preview must not end playback"
    );
    assert!(backend.loaded);
    assert!(backend.user_paused);
    assert!(backend.paused);
    assert!(backend.worker.as_ref().unwrap().is_paused());
    assert_eq!(backend.position_seconds, Some(position_seconds));
    assert!(backend.video_output_queue.take_frame().is_none());
}

#[track_caller]
fn accept_video_range(listener: &TcpListener, len: usize) -> (TcpStream, usize) {
    let timeout = Duration::from_secs(3);
    let deadline = Instant::now() + timeout;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for video range"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    let mut offset = None;
    let mut has_header = false;
    for line in BufReader::new(&stream).lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        if let Some(range) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
            offset = Some(range.split_once('-').unwrap().0.parse::<usize>().unwrap());
        }
        has_header |= line.eq_ignore_ascii_case("x-seek-test: fixture");
    }
    assert!(has_header, "all replacement requests must preserve headers");
    let offset = offset.expect("playback requests a byte range");
    write!(
        stream,
        "HTTP/1.1 206 Partial Content\r\n\
         Content-Length: {}\r\n\
         Content-Range: bytes {offset}-{}/{len}\r\n\
         Connection: close\r\n\r\n",
        len - offset,
        len - 1,
    )
    .unwrap();
    (stream, offset)
}

fn seek_past_stalled_http_response(
    first_target: f64,
    mode: PlaybackCacheMode,
    seek_mode: PlaybackSeekMode,
) -> (usize, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let video = video_bytes(320, 180);
    let mut backend = FfmpegBackend::new().unwrap();
    backend
        .load(BackendLoadRequest {
            url: format!("http://{}/video.y4m", listener.local_addr().unwrap()),
            http_headers: vec![("X-Seek-Test".into(), "fixture".into())],
            content_length: Some(video.len() as u64),
            start_position_seconds: 4.5,
            selected_tracks: Default::default(),
            cache_config: PlaybackCacheConfig {
                mode,
                hardware_decode: HardwareDecodeMode::Off,
                ..Default::default()
            },
        })
        .unwrap();

    // Leave a gap between the probe and the initial playback range for both seeks.
    let (mut probe, offset) = accept_video_range(&listener, video.len());
    assert_eq!(offset, 0);
    // FFmpeg can close the probe socket as soon as it identifies the stream.
    let _ = probe.write_all(&video[..1024 * 1024]);
    let (mut playback, start) = accept_video_range(&listener, video.len());
    playback.write_all(&video[start..]).unwrap();
    wait_for_frame(&mut backend, 4.5);

    let seek = |backend: &mut FfmpegBackend, position_seconds| {
        backend
            .command(crate::BackendCommand::Seek {
                position_seconds,
                mode: seek_mode,
            })
            .unwrap();
    };
    seek(&mut backend, first_target);
    let (stalled, first) = accept_video_range(&listener, video.len());
    assert!(first < start);
    // Keep the first response open without sending a single byte of its body.
    seek(&mut backend, 2.0);
    let (mut replacement, second) = accept_video_range(&listener, video.len());
    replacement.write_all(&video[second..]).unwrap();
    assert_target_frame(&wait_for_frame(&mut backend, 2.0), 2.0);
    drop(stalled);
    backend.stop().unwrap();
    (first, second)
}

#[test]
fn backward_seek_supersedes_a_stalled_http_preroll() {
    for mode in [PlaybackSeekMode::Fast, PlaybackSeekMode::Precise] {
        let (first, second) =
            seek_past_stalled_http_response(3.5, PlaybackCacheMode::Enabled, mode);
        assert!(second < first);
    }
}

#[test]
fn backward_seek_restarts_stalled_http_at_the_same_frame() {
    // Both 2.04 and 2.0 round to frame 20 in the 10 fps fixture.
    for mode in [PlaybackSeekMode::Fast, PlaybackSeekMode::Precise] {
        let (first, second) =
            seek_past_stalled_http_response(2.04, PlaybackCacheMode::Enabled, mode);
        assert_eq!(second, first);
    }
}

#[test]
fn backward_seek_interrupts_native_http_without_cache() {
    for mode in [PlaybackSeekMode::Fast, PlaybackSeekMode::Precise] {
        let (first, second) =
            seek_past_stalled_http_response(3.5, PlaybackCacheMode::Disabled, mode);
        assert!(second < first);
    }
}

#[test]
fn backward_seek_renews_native_http_at_the_same_frame() {
    for mode in [PlaybackSeekMode::Fast, PlaybackSeekMode::Precise] {
        let (first, second) =
            seek_past_stalled_http_response(2.04, PlaybackCacheMode::Disabled, mode);
        assert_eq!(second + 1, first);
    }
}

#[test]
fn same_frame_seek_before_first_read_renews_the_unfulfilled_request() {
    for mode in [PlaybackCacheMode::Enabled, PlaybackCacheMode::Disabled] {
        replace_unread_http_seek(mode, 2.04);
    }
}

#[test]
fn short_forward_seek_after_reversal_does_not_read_through_a_stalled_response() {
    for mode in [PlaybackCacheMode::Enabled, PlaybackCacheMode::Disabled] {
        replace_unread_http_seek(mode, 1.9);
    }
}

fn replace_unread_http_seek(mode: PlaybackCacheMode, initial_target: f64) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/video.y4m", listener.local_addr().unwrap());
    let headers = [("X-Seek-Test".into(), "fixture".into())];
    // Keep one frame below AVIO's 32 KiB short forward seek threshold.
    const FRAME_BYTES: usize = 160 * 120 * 3 / 2 + b"FRAME\n".len();
    let delta = if initial_target < 2.0 { FRAME_BYTES } else { 0 };
    let video = video_bytes(160, 120);
    let len = video.len();
    let (sent, received) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut probe, offset) = accept_video_range(&listener, len);
        assert_eq!(offset, 0);
        let _ = probe.write_all(&video[..256 * 1024]);
        let (stalled, first) = accept_video_range(&listener, len);
        sent.send(first).unwrap();
        let (mut replacement, second) = accept_video_range(&listener, len);
        // The cached reader can renew at the original cursor and consume
        // the gap. Native HTTP may seek back one byte to force a new Range.
        assert!(second == first || second + 1 == first || second == first + delta);
        let _ = replacement.write_all(&video[second..]);
        drop(stalled);
    });
    let control = Arc::new(FfmpegControl::new(PlaybackSessionId(1)));
    let cache = CachedInputSource::new(
        &url,
        &headers,
        Some(len as u64),
        &PlaybackCacheConfig {
            mode,
            ..Default::default()
        },
        control.clone(),
        mpsc::channel().0,
    )
    .unwrap();
    let mut input = FormatContext::open(
        &url,
        &headers,
        InputProbeProfile::Fast,
        &cache,
        control.clone(),
    )
    .unwrap();
    let stream = input
        .best_stream(ffi::AVMediaType::AVMEDIA_TYPE_VIDEO)
        .unwrap()
        .unwrap();
    let generation = Arc::new(std::sync::atomic::AtomicU64::new(1));
    input.begin_demux_input(1, &generation);
    input.seek_stream(stream, initial_target).unwrap();
    let first = received.recv_timeout(Duration::from_secs(3)).unwrap();
    let callback = unsafe { (*input.as_mut_ptr()).interrupt_callback };
    let interrupted = || unsafe { callback.callback.unwrap()(callback.opaque) != 0 };
    let seek = control.request_seek();
    assert!(!interrupted(), "a reader intent alone must not cancel I/O");
    // No av_read_frame between the two permits. AVIO can skip the second
    // seek callback or try to read the small gap on the blocked response.
    generation.store(2, Ordering::Release);
    // Custom AVIO observes cancellation in its own read/seek callbacks.
    assert_eq!(interrupted(), mode == PlaybackCacheMode::Disabled);
    input.begin_demux_input(2, &generation);
    assert!(!interrupted());
    let direct = unsafe { (*(*input.as_mut_ptr()).pb).direct };
    input.seek_stream(stream, 2.0).unwrap();
    assert_eq!(unsafe { (*(*input.as_mut_ptr()).pb).direct }, direct);
    control.finish_seek(seek);
    let mut packet = AvPacket::new().unwrap();
    assert!(unsafe { ffi::av_read_frame(input.as_mut_ptr(), packet.as_mut_ptr()) } >= 0);
    // AVSEEK_FLAG_BACKWARD can include the preceding frame. Y4M packet
    // payloads start after the six-byte frame header at the seek offset.
    let pts = unsafe { (*packet.as_mut_ptr()).pts };
    assert_eq!(
        unsafe { (*packet.as_mut_ptr()).pos },
        (first + delta + b"FRAME\n".len()) as i64
    );
    if pts == 19 {
        packet.unref();
        assert!(unsafe { ffi::av_read_frame(input.as_mut_ptr(), packet.as_mut_ptr()) } >= 0);
    }
    assert_eq!(unsafe { (*packet.as_mut_ptr()).pts }, 20);
    assert_eq!(unsafe { *(*packet.as_mut_ptr()).data }, 16 + 20 * 3);
    control.shutdown();
    assert!(interrupted());
    drop(input);
    server.join().unwrap();
}

#[test]
fn paused_seek_displays_forward_and_backward_target_frames_without_resuming() {
    let file = video_fixture();
    for seekable_cache in [
        PlaybackSeekableCacheMode::Auto,
        PlaybackSeekableCacheMode::Disabled,
    ] {
        let mut backend = open_video(&file, seekable_cache);
        for position_seconds in [3.0, 1.0, 4.2] {
            backend.seek_to(position_seconds).unwrap();
            let frame = wait_for_frame(&mut backend, position_seconds);
            assert_target_frame(&frame, position_seconds);
            assert_remains_paused(&mut backend, position_seconds);
        }
        backend.stop().unwrap();
    }
}

#[test]
fn consecutive_paused_seeks_show_the_latest_target_and_resume_from_that_frame() {
    let file = video_fixture();
    let mut backend = open_video(&file, PlaybackSeekableCacheMode::Auto);
    for position_seconds in [3.1, 1.7, 4.8] {
        backend.seek_to(position_seconds).unwrap();
    }
    let frame = wait_for_frame(&mut backend, 4.8);
    assert_target_frame(&frame, 4.8);
    assert_remains_paused(&mut backend, 4.8);

    backend.resume().unwrap();
    let next = wait_for_frame(&mut backend, 4.9);
    assert!(next.pts.unwrap().nsecs > frame.pts.unwrap().nsecs);
    assert!(!backend.user_paused);
    backend.stop().unwrap();
}

#[test]
fn paused_seek_near_eof_can_seek_again_and_hold_the_final_frame() {
    let file = video_fixture();
    let mut backend = open_video(&file, PlaybackSeekableCacheMode::Disabled);
    for position_seconds in [5.0, 1.2, 5.9, 2.0, 5.9] {
        backend.seek_to(position_seconds).unwrap();
        let frame = wait_for_frame(&mut backend, position_seconds);
        assert_target_frame(&frame, position_seconds);
        assert_remains_paused(&mut backend, position_seconds);
    }
    backend.stop().unwrap();
}

#[test]
fn paused_seek_to_exact_duration_displays_final_frame_and_finishes_buffering() {
    let file = video_fixture();
    for cache in [
        PlaybackSeekableCacheMode::Auto,
        PlaybackSeekableCacheMode::Disabled,
    ] {
        for mode in [PlaybackSeekMode::Precise, PlaybackSeekMode::Fast] {
            let mut backend = open_video(&file, cache);
            for position in [5.99, 6.0] {
                backend.seek_to_with_mode(position, mode).unwrap();
                let frame = wait_for_frame(&mut backend, 5.9);
                assert_target_frame(&frame, 5.9);
                assert_remains_paused(&mut backend, position);
            }
            backend.seek_to(2.0).unwrap();
            assert_target_frame(&wait_for_frame(&mut backend, 2.0), 2.0);
            backend.resume().unwrap();
            assert!(wait_for_frame(&mut backend, 2.1).pts.unwrap().nsecs > 2_000_000_000);
            backend.stop().unwrap();
        }
    }
}

#[test]
fn repeated_paused_seeks_from_eof_keep_decoder_generations_ready() {
    let file = video_fixture();
    let mut backend = open_video(&file, PlaybackSeekableCacheMode::Disabled);
    for _ in 0..12 {
        backend.seek_to(6.0).unwrap();
        assert_target_frame(&wait_for_frame(&mut backend, 5.9), 5.9);
        backend.seek_to(1.2).unwrap();
        assert_target_frame(&wait_for_frame(&mut backend, 1.2), 1.2);
    }
    backend.stop().unwrap();
}
