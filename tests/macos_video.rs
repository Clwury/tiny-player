//! End-to-end tests for the two macOS presentation paths.
//! Run without TINY_HWDEC so each load uses its own policy.
#![cfg(target_os = "macos")]

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use gpui::{Bounds, ContentMask, DevicePixels, PaintSurface, Point, ScaledPixels, Scene, size};
use gpui_platform_apple::metal_renderer::MetalRenderer;
use tiny_playback::{
    BackendControl, BackendEventKind, BackendLoadRequest, FfmpegBackend, HardwareDecodeMode,
    PlaybackCacheConfig, PlaybackTrack, PlaybackTrackSelection, PresentedFrame, RenderSize,
    VideoDestination, VideoPresenter,
};

#[path = "support/macos.rs"]
mod fixture;

fn sample(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("crates/tiny-playback/src/backend/ffmpeg/codec/tests/data")
        .join(name)
}

struct Player {
    presenter: VideoPresenter,
    backend: FfmpegBackend,
}

impl Player {
    fn new() -> Result<Self> {
        let backend = FfmpegBackend::new()?;
        let presenter = VideoPresenter::new(backend.video_output())?;
        Ok(Self { backend, presenter })
    }

    fn load(&mut self, path: &Path, hardware_decode: HardwareDecodeMode) -> Result<()> {
        self.load_with_tracks(path, hardware_decode, Default::default())
    }

    fn load_with_tracks(
        &mut self,
        path: &Path,
        hardware_decode: HardwareDecodeMode,
        selected_tracks: PlaybackTrackSelection,
    ) -> Result<()> {
        self.backend.load(BackendLoadRequest {
            url: path.to_string_lossy().into_owned(),
            http_headers: Vec::new(),
            content_length: None,
            start_position_seconds: 0.,
            selected_tracks,
            cache_config: PlaybackCacheConfig {
                hardware_decode,
                ..Default::default()
            },
        })?;
        Ok(())
    }

    fn frame(&mut self, width: u32, height: u32) -> Result<PresentedFrame> {
        self.frame_after(width, height, None)
    }

    fn frame_after(
        &mut self,
        width: u32,
        height: u32,
        ready: Option<fn(&BackendEventKind) -> bool>,
    ) -> Result<PresentedFrame> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut received = ready.is_none();
        while Instant::now() < deadline {
            for event in self.backend.poll_events() {
                received |= ready.is_some_and(|predicate| predicate(&event.kind));
                match event.kind {
                    BackendEventKind::LoadFailed(message) | BackendEventKind::Fatal(message) => {
                        bail!(message)
                    }
                    BackendEventKind::PlaybackInfoChanged(Some(info)) => {
                        eprintln!("decoder = {:?}", info.hardware_decode_backend);
                    }
                    _ => {}
                }
            }
            if let Some(frame) = self
                .presenter
                .render_frame(RenderSize { width, height }, VideoDestination::core_video())?
                && received
            {
                return Ok(frame);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        bail!(
            "timed out waiting for a video frame, matching event received = {received}, {:?}",
            self.presenter.snapshot()
        )
    }
}

#[test]
fn software_sdr_and_unsupported_hdr() -> Result<()> {
    let mut player = Player::new()?;
    player.load(&sample("vaapi_h264.mkv"), HardwareDecodeMode::Off)?;
    let PresentedFrame::Bgra(frame) = player.frame(320, 180)? else {
        bail!("expected BGRA")
    };
    assert_eq!(frame.bytes().len(), 320 * 180 * 4);
    assert!(
        frame
            .bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255)
    );
    player.backend.stop()?;

    let mut player = Player::new()?;
    player.load(&sample("vaapi_hevc10.mkv"), HardwareDecodeMode::Off)?;
    let error = player.frame(320, 180).unwrap_err();
    assert!(error.to_string().contains("SDR"), "{error}");
    player.backend.stop()?;
    Ok(())
}

fn draw(renderer: &mut MetalRenderer, frame: PresentedFrame) -> Result<image::RgbaImage> {
    let PresentedFrame::CoreVideo(frame) = frame else {
        bail!("unexpected CPU copyback")
    };
    let image_buffer = frame.into_pixel_buffer();
    let bounds = Bounds {
        origin: Point::default(),
        size: size(ScaledPixels(320.), ScaledPixels(180.)),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        image_buffer,
    });
    scene.finish();
    let image =
        renderer.render_scene_to_image(&scene, size(DevicePixels(320), DevicePixels(180)))?;
    ensure!(
        image.get_pixel(32, 32)[3] == 255,
        "transparent video output"
    );
    Ok(image)
}

#[test]
#[ignore = "requires VideoToolbox, IOSurface, Metal and ffmpeg with libx265"]
fn videotoolbox_to_gpui_metal() -> Result<()> {
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let mut player = Player::new()?;
    player.load(&sample("vaapi_h264.mkv"), HardwareDecodeMode::Auto)?;
    let held = player.frame(320, 180)?;
    draw(&mut renderer, player.frame(161, 91)?)?;
    player.backend.pause()?;
    player.backend.seek(2.)?;
    draw(&mut renderer, player.frame(320, 180)?)?;
    player.backend.seek(0.5)?;
    draw(&mut renderer, player.frame(320, 180)?)?;
    player.backend.set_playback_rate(1.5)?;
    player.backend.resume()?;
    draw(&mut renderer, player.frame(320, 180)?)?;
    let output = player.presenter.snapshot().output;
    eprintln!("H.264 {output:?}");
    assert!(output.core_video_frames >= 5);
    assert_eq!(output.bgra_bytes, 0);
    assert_eq!(output.copyback_frames, 0);
    assert_eq!(output.copyback_bytes, 0);
    player.backend.stop()?;
    drop(player);
    // The old pool and decoding session have been destroyed.
    draw(&mut renderer, held)?;

    for (format, range, matrix) in [
        ("yuv420p", "tv", "bt709"),
        ("yuv420p", "pc", "smpte170m"),
        ("yuv420p10le", "tv", "bt709"),
    ] {
        compare_hevc_bars(&mut renderer, format, range, matrix)?;
    }

    let mut player = Player::new()?;
    player.load(&sample("vaapi_hevc10.mkv"), HardwareDecodeMode::Auto)?;
    let error = player.frame(320, 180).unwrap_err();
    assert!(error.to_string().contains("SDR"), "{error}");
    assert_eq!(player.presenter.snapshot().output.copyback_frames, 0);
    player.backend.stop()?;
    Ok(())
}

fn compare_hevc_bars(
    renderer: &mut MetalRenderer,
    pixel_format: &str,
    range: &str,
    matrix: &str,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let clip = dir.path().join("bars.mkv");
    let encoded = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "smptehdbars=size=320x180:rate=12:duration=4",
            "-pix_fmt",
            pixel_format,
            "-color_range",
            range,
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            "log-level=error:pools=2:keyint=12",
            "-colorspace",
            matrix,
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
        ])
        .arg(&clip)
        .status()?;
    ensure!(encoded.success(), "failed to create HEVC SDR fixture");
    let mut player = Player::new()?;
    player.load(&clip, HardwareDecodeMode::Off)?;
    let PresentedFrame::Bgra(reference) = player.frame(320, 180)? else {
        bail!("expected software reference")
    };
    player.load(&clip, HardwareDecodeMode::ForceVideoToolbox)?;
    let actual = draw(renderer, player.frame(320, 180)?)?;
    eprintln!(
        "HEVC {pixel_format}, {range}, {matrix}: {:?}",
        player.presenter.snapshot().output
    );
    assert_eq!(player.presenter.snapshot().output.copyback_frames, 0);
    // Sample inside the bars, away from subsampled chroma boundaries.
    for x in [52, 88, 124, 160, 196, 232, 268] {
        let pixel = actual.get_pixel(x, 36);
        let offset = ((36 * 320 + x) * 4) as usize;
        let bgra = &reference.bytes()[offset..offset + 4];
        for channel in 0..3 {
            assert!(
                pixel[channel].abs_diff(bgra[2 - channel]) <= 8,
                "x={x}, Metal RGBA={pixel:?}, CPU BGRA={bgra:?}"
            );
        }
    }
    player.backend.seek(2.25)?;
    draw(renderer, player.frame(320, 180)?)?;
    player.load(&clip, HardwareDecodeMode::ForceVideoToolboxCopy)?;
    let PresentedFrame::Bgra(copy) = player.frame(320, 180)? else {
        bail!("missing copyback")
    };
    assert_eq!(copy.size(), reference.size());
    let stats = player.presenter.snapshot().output;
    let bytes_per_sample = if pixel_format == "yuv420p10le" { 2 } else { 1 };
    assert!(stats.copyback_frames > 0);
    assert_eq!(
        stats.copyback_bytes,
        stats.copyback_frames * 320 * 180 * 3 / 2 * bytes_per_sample
    );
    assert!(stats.last_input.is_some_and(|s| s.starts_with("VT ")));
    player.backend.stop()?;
    Ok(())
}

#[test]
#[ignore = "requires VideoToolbox, CoreAudio and ffmpeg with libx265"]
fn videotoolbox_sdr_with_audio_switch_text_and_pgs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let clip = dir.path().join("tracks.mkv");
    fixture::write_clip(&clip)?;
    let mut player = Player::new()?;
    player.load_with_tracks(
        &clip,
        HardwareDecodeMode::ForceVideoToolbox,
        PlaybackTrackSelection {
            audio_stream_index: Some(1),
            subtitle_stream_index: Some(3),
            ..Default::default()
        },
    )?;
    let text = player.frame_after(320, 180, Some(|event| {
        matches!(event, BackendEventKind::SubtitleChanged(Some(cue)) if cue.text.contains("Tiny Player SDR"))
    })).context("first video frame with SRT text")?;
    assert!(matches!(text, PresentedFrame::CoreVideo(_)));

    player.backend.set_audio_track(Some(2), 0.25)?;
    let switched = player
        .frame_after(
            320,
            180,
            Some(|event| {
                matches!(event, BackendEventKind::PlaybackAudioInfoChanged(Some(info))
                if info.codec.eq_ignore_ascii_case("flac"))
            }),
        )
        .context("audio switch from AAC to FLAC")?;
    assert!(matches!(switched, PresentedFrame::CoreVideo(_)));

    let pgs = PlaybackTrack::new(4, "Bitmap", false).with_codec(Some("hdmv_pgs_subtitle".into()));
    player.backend.set_subtitle_track(Some(pgs), 0.5)?;
    let bitmap = player
        .frame_after(
            320,
            180,
            Some(|event| {
                matches!(event, BackendEventKind::SubtitleChanged(Some(cue))
            if cue.bitmaps.iter().any(|b| b.width == 32 && b.height == 8))
            }),
        )
        .context("subtitle switch from SRT to PGS")?;
    assert!(matches!(bitmap, PresentedFrame::CoreVideo(_)));
    player.backend.set_subtitle_track(None, 1.5)?;
    let stats = player.presenter.snapshot().output;
    assert!(stats.core_video_frames >= 3);
    assert_eq!(stats.copyback_frames, 0);
    assert_eq!(stats.bgra_bytes, 0);
    player.backend.stop()?;
    Ok(())
}

#[test]
#[ignore = "requires 4K VideoToolbox decoding, CoreAudio and ffmpeg with libx264"]
fn videotoolbox_drains_uhd_60fps_with_bounded_surfaces() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let clip = dir.path().join("uhd.mkv");
    let encoded = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "color=c=teal:size=3840x2160:rate=60:duration=2",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=stereo:sample_rate=48000:d=2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-threads",
            "4",
            "-colorspace",
            "bt709",
            "-c:a",
            "aac",
        ])
        .arg(&clip)
        .status()?;
    ensure!(encoded.success(), "failed to create the 4K SDR fixture");
    let mut player = Player::new()?;
    player.load_with_tracks(
        &clip,
        HardwareDecodeMode::ForceVideoToolbox,
        PlaybackTrackSelection {
            audio_stream_index: Some(1),
            ..Default::default()
        },
    )?;
    let mut ended = false;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        for event in player.backend.poll_events() {
            match event.kind {
                BackendEventKind::LoadFailed(error) | BackendEventKind::Fatal(error) => {
                    bail!(error)
                }
                BackendEventKind::PlaybackEnded => ended = true,
                _ => {}
            }
        }
        if let Some(frame) = player.presenter.render_frame(
            RenderSize {
                width: 1920,
                height: 1080,
            },
            VideoDestination::core_video(),
        )? {
            ensure!(
                matches!(frame, PresentedFrame::CoreVideo(_)),
                "unexpected CPU output"
            );
        }
        if ended && !player.presenter.snapshot().needs_animation_frame() {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let snapshot = player.presenter.snapshot();
    eprintln!("UHD 60 fps {snapshot:?}");
    ensure!(
        ended && !snapshot.needs_animation_frame(),
        "output failed to drain"
    );
    // More than one surface budget must make it through. Allow scheduling
    // drops when running concurrently with other hardware tests.
    assert!(snapshot.output.core_video_frames > 16);
    assert_eq!(snapshot.output.copyback_bytes, 0);
    assert_eq!(snapshot.output.bgra_frames, 0);
    player.backend.stop()?;
    Ok(())
}
