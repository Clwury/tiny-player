use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
};

use crate::render_host::{DecodedFrame, FramePixels};
#[cfg(not(target_os = "macos"))]
use crate::render_host::{RawVideoFormat, RawVideoPlanes};
use crate::{BackendControl, BackendLoadRequest, HardwareDecodeMode, PlaybackSeekableCacheMode};

use super::super::{
    FormatContext, HTTP_CACHE_SEEK_FIRST_BYTE_TIMEOUT, HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES,
    seconds_to_nsecs,
};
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

fn poll_fixture_events(backend: &mut FfmpegBackend) {
    for event in backend.poll_events() {
        match event.kind {
            BackendEventKind::LoadFailed(error) | BackendEventKind::Fatal(error) => {
                panic!("fixture playback failed: {error}");
            }
            _ => {}
        }
    }
}

fn wait_for_frame(backend: &mut FfmpegBackend, position_seconds: f64) -> DecodedFrame {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        poll_fixture_events(backend);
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
    let expected_luma = 16 + (position_seconds * 10.0).round() as u8 * 3;
    #[cfg(target_os = "macos")]
    {
        let FramePixels::Bgra8(pixels) = &frame.pixels else {
            panic!("software fixture must produce a BGRA frame");
        };
        // Neutral chroma and limited-range Y give equal B, G and R.
        let gray = (f32::from(expected_luma - 16) * 255.0 / 219.0).round() as u8;
        assert!(
            pixels[..3].iter().all(|v| v.abs_diff(gray) <= 2),
            "expected {gray}, got {:?}",
            &pixels[..4]
        );
        assert_eq!(pixels[3], 255);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let FramePixels::RawVideo(raw) = &frame.pixels else {
            panic!("software fixture must produce a raw video frame");
        };
        assert_eq!(raw.format, RawVideoFormat::I420);
        let RawVideoPlanes::Owned(planes) = &raw.planes else {
            panic!("software frames must not retain decoder buffers");
        };
        assert_eq!(planes[0].data[0], expected_luma);
        assert_eq!(planes[1].data[0], 128);
        assert_eq!(planes[2].data[0], 128);
    }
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
    let (mut stream, offset, _) = read_video_range(listener, Duration::from_secs(3));
    send_range_headers(&mut stream, offset, len, len);
    (stream, offset)
}

#[track_caller]
fn read_video_range(
    listener: &TcpListener,
    timeout: Duration,
) -> (TcpStream, usize, Option<usize>) {
    let deadline = Instant::now() + timeout;
    let mut request = loop {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for video range");
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(deadline - now)).unwrap();
                let mut reader = BufReader::new(stream);
                // A superseded seek can close TCP before sending its request.
                // Only skip an empty connection, under the original deadline.
                if !reader.fill_buf().unwrap().is_empty() {
                    break reader;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    };
    let mut offsets = None;
    let mut has_header = false;
    for line in (&mut request).lines() {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        if let Some(range) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
            let (start, end) = range.split_once('-').unwrap();
            offsets = Some((start.parse().unwrap(), end.parse().ok()));
        }
        has_header |= line.eq_ignore_ascii_case("x-seek-test: fixture");
    }
    assert!(has_header, "all replacement requests must preserve headers");
    let (offset, end) = offsets.expect("playback requests a byte range");
    let stream = request.into_inner();
    stream.set_write_timeout(Some(timeout)).unwrap();
    (stream, offset, end)
}

#[test]
fn cancelled_connection_before_http_request_does_not_consume_the_next_range() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    drop(TcpStream::connect(addr).unwrap());
    let mut request = TcpStream::connect(addr).unwrap();
    request
        .write_all(b"GET /video.y4m HTTP/1.1\r\nRange: bytes=10-20\r\nX-Seek-Test: fixture\r\n\r\n")
        .unwrap();
    let (_, start, end) = read_video_range(&listener, Duration::from_secs(3));
    assert_eq!((start, end), (10, Some(20)));
}

fn send_range_headers(stream: &mut TcpStream, offset: usize, end: usize, len: usize) {
    write!(
        stream,
        "HTTP/1.1 206 Partial Content\r\n\
         Content-Length: {}\r\n\
         Content-Range: bytes {offset}-{}/{len}\r\n\
         Connection: close\r\n\r\n",
        end - offset,
        end - 1,
    )
    .unwrap();
}

fn open_http_video(mode: PlaybackCacheMode) -> (FfmpegBackend, TcpListener, Vec<u8>, usize) {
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
    (backend, listener, video, start)
}

// Playback continues while this thread serves the HTTP body. Capture the
// first frame of the new session before later frames can evict it.
struct FirstSeekFrame {
    session: PlaybackSessionId,
    _wakeup: Arc<dyn Fn() + Send + Sync>,
    frame: Receiver<DecodedFrame>,
}

impl FirstSeekFrame {
    fn watch(backend: &FfmpegBackend) -> Self {
        let session = backend.current_session_id;
        let queue = backend.video_output_queue.clone();
        let (tx, frame) = mpsc::sync_channel(1);
        let captured = AtomicBool::new(false);
        let wakeup: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !captured.load(Ordering::Relaxed)
                && queue.presentation_identity().0 == session
                && let Some(frame) = queue.take_next_frame()
            {
                captured.store(true, Ordering::Relaxed);
                let _ = tx.try_send(frame);
            }
        });
        backend
            .video_output_queue
            .set_presenter_wakeup(Arc::downgrade(&wakeup));
        Self {
            session,
            _wakeup: wakeup,
            frame,
        }
    }

    #[track_caller]
    fn wait(self, backend: &mut FfmpegBackend) -> DecodedFrame {
        let frame = self.frame.recv_timeout(Duration::from_secs(3));
        poll_fixture_events(backend);
        assert_eq!(backend.current_session_id, self.session);
        assert_eq!(
            backend.video_output_queue.presentation_identity().0,
            self.session
        );
        let frame = frame.expect("no frame delivered after the HTTP seek");
        assert!(backend.loaded);
        frame
    }
}

#[test]
fn http_seek_captures_the_first_session_frame_even_when_the_reader_falls_behind() {
    let mut backend = FfmpegBackend::new().unwrap();
    let queue = backend.video_output_queue.clone();
    let previous = backend.current_session_id;
    backend.current_session_id = previous.next();
    let session = backend.current_session_id;
    let first = FirstSeekFrame::watch(&backend);
    assert!(queue.push(previous, test_queued_video_frame(4_500_000_000).frame));
    queue.begin_session(session);
    for index in 0..queue.snapshot().queue_capacity + 2 {
        let pts = 2_000_000_000 + index as u64 * 100_000_000;
        assert!(queue.push(session, test_queued_video_frame(pts).frame));
    }
    assert_eq!(queue.snapshot().dropped_frames, 1);
    assert_eq!(first.wait(&mut backend).pts.unwrap().nsecs, 2_000_000_000);
}

fn seek_past_stalled_http_response(
    first_target: f64,
    mode: PlaybackCacheMode,
    seek_mode: PlaybackSeekMode,
) -> (usize, usize) {
    let (mut backend, listener, video, start) = open_http_video(mode);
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
    let first_frame = FirstSeekFrame::watch(&backend);
    let (mut replacement, second) = accept_video_range(&listener, video.len());
    replacement.write_all(&video[second..]).unwrap();
    assert_target_frame(&first_frame.wait(&mut backend), 2.0);
    drop(stalled);
    backend.stop().unwrap();
    (first, second)
}

#[test]
fn final_fast_seek_recovers_when_headers_stall_and_the_retry_body_is_slow() {
    recover_last_seek(false);
}

#[test]
fn final_fast_seek_shares_one_timeout_between_headers_and_first_body_bytes() {
    recover_last_seek(true);
}

fn recover_last_seek(send_headers: bool) {
    let (mut backend, listener, video, _) = open_http_video(PlaybackCacheMode::Enabled);
    let len = video.len();
    let mut stalled = Vec::new();
    for target in [3.5, 3.0] {
        backend
            .seek_to_with_mode(target, PlaybackSeekMode::Fast)
            .unwrap();
        stalled.push(accept_video_range(&listener, len).0);
    }
    backend
        .seek_to_with_mode(2.0, PlaybackSeekMode::Fast)
        .unwrap();
    let first_frame = FirstSeekFrame::watch(&backend);
    let (mut last, offset, end) = read_video_range(&listener, Duration::from_secs(3));
    assert_eq!(end, Some(len - 1));
    let started = Instant::now();
    if send_headers {
        // Leave only part of the budget for a 206 body that never arrives.
        thread::sleep(Duration::from_secs(3));
        send_range_headers(&mut last, offset, len, len);
    }

    let remaining = Duration::from_secs(7)
        .checked_sub(started.elapsed())
        .expect("timed out before retry");
    let (mut retry, start, end) = read_video_range(&listener, remaining);
    assert!(started.elapsed() >= Duration::from_secs(4));
    let resume = offset + HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES as usize;
    assert_eq!((start, end), (offset, Some(resume - 1)));
    send_range_headers(&mut retry, start, resume, len);
    if !send_headers {
        // A single body byte ends the seek deadline even on a bounded retry.
        // The remainder must still use the steady-state network read timeout.
        retry.write_all(&video[start..start + 1]).unwrap();
        thread::sleep(HTTP_CACHE_SEEK_FIRST_BYTE_TIMEOUT + Duration::from_millis(250));
        retry.write_all(&video[start + 1..resume]).unwrap();
    } else {
        retry.write_all(&video[start..resume]).unwrap();
    }
    let (mut continuation, start, end) = read_video_range(&listener, Duration::from_secs(3));
    assert_eq!((start, end), (resume, Some(len - 1)));
    send_range_headers(&mut continuation, start, len, len);
    continuation.write_all(&video[start..]).unwrap();
    assert_target_frame(&first_frame.wait(&mut backend), 2.0);
    backend.stop().unwrap();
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
        // The second seek can interrupt FFmpeg while it is still parsing the
        // first response headers. It then opens the original range directly.
        // After the first seek has committed, AVIO needs the one-byte rewind.
        // In both cases the stalled socket stays open and we verify frame 20.
        assert!(
            second == first || second + 1 == first,
            "{first} -> {second}"
        );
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
        if mode == PlaybackCacheMode::Disabled && delta == 0 {
            // Here the caller waits for seek_stream to return before replacing
            // the request, so this always exercises the committed AVIO cursor.
            assert_eq!(second + 1, first);
        } else {
            assert!(second == first || second + 1 == first || second == first + delta);
        }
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
