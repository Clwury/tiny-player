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
    destination: VideoDestination,
    presenter: VideoPresenter,
    backend: FfmpegBackend,
}

impl Player {
    fn new() -> Result<Self> {
        let backend = FfmpegBackend::new()?;
        let presenter = VideoPresenter::new(backend.video_output())?;
        Ok(Self {
            backend,
            presenter,
            destination: VideoDestination::core_video(),
        })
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
                .render_frame(RenderSize { width, height }, self.destination.clone())?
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
fn software_sdr_and_hdr_headless() -> Result<()> {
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
    player.destination = VideoDestination::default();
    let PresentedFrame::Bgra(mapped) = player.frame(320, 180)? else {
        bail!("expected tone mapped BGRA")
    };
    assert!(
        mapped
            .bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 8 && p[3] == 255)
    );
    player.backend.stop()?;
    Ok(())
}

fn scene_for(frame: PresentedFrame) -> Result<Scene> {
    scene_at_size(frame, 320., 180.)
}

fn scene_at_size(frame: PresentedFrame, width: f32, height: f32) -> Result<Scene> {
    let PresentedFrame::CoreVideo(frame) = frame else {
        bail!("unexpected CPU copyback")
    };
    let (image_buffer, color) = frame.into_parts();
    let bounds = Bounds {
        origin: Point::default(),
        size: size(ScaledPixels(width), ScaledPixels(height)),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(PaintSurface {
        order: 0,
        bounds,
        content_mask: ContentMask { bounds },
        image_buffer,
        video_color: Some(color),
    });
    scene.finish();
    Ok(scene)
}

fn draw(renderer: &mut MetalRenderer, frame: PresentedFrame) -> Result<image::RgbaImage> {
    let scene = scene_for(frame)?;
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
    assert_eq!(output.native_frames, output.core_video_frames);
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
    draw(&mut renderer, player.frame(320, 180)?)?;
    assert_eq!(
        player.presenter.snapshot().output.last_signal,
        Some("HDR10 / PQ")
    );
    assert!(player.presenter.snapshot().output.native_frames > 0);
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
    player.destination = VideoDestination::core_video_transfer();
    player.backend.seek(2.25)?;
    draw(renderer, player.frame(320, 180)?)?;
    assert_eq!(
        player.presenter.snapshot().output.last_output,
        Some("CoreVideo 420f")
    );
    // A CPU destination still needs a download from the same decoder.
    player.destination = VideoDestination::default();
    player.load(&clip, HardwareDecodeMode::ForceVideoToolbox)?;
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
    fixture::write_clip(&clip, false)?;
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
#[ignore = "requires 4K VideoToolbox decoding, Metal, CoreAudio and ffmpeg with libx264"]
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
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    drain_uhd(&mut renderer, &clip, true)?;
    drain_uhd(&mut renderer, &clip, false)
}

fn drain_uhd(renderer: &mut MetalRenderer, clip: &Path, native: bool) -> Result<()> {
    use objc2_metal::{MTLCommandBuffer, MTLCommandBufferStatus};
    let mut player = Player::new()?;
    player.load_with_tracks(
        clip,
        HardwareDecodeMode::ForceVideoToolbox,
        PlaybackTrackSelection {
            audio_stream_index: Some(1),
            ..Default::default()
        },
    )?;
    let mut completed = 0;
    let mut gpu_ms = 0.;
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
            if native {
                VideoDestination::core_video()
            } else {
                VideoDestination::core_video_transfer()
            },
        )? {
            let scene = scene_at_size(frame, 1920., 1080.)?;
            let commands =
                renderer.render_scene(&scene, size(DevicePixels(1920), DevicePixels(1080)))?;
            // The scene may retire immediately after submission. Only the
            // command buffer completion handler keeps the source alive.
            drop(scene);
            commands.waitUntilCompleted();
            assert_eq!(commands.status(), MTLCommandBufferStatus::Completed);
            gpu_ms += 1000. * (commands.GPUEndTime() - commands.GPUStartTime());
            completed += 1;
        }
        if ended && !player.presenter.snapshot().needs_animation_frame() {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let snapshot = player.presenter.snapshot();
    eprintln!(
        "UHD 60 fps native={native}, completed={completed}, GPU mean {:.3} ms {snapshot:?}",
        gpu_ms / completed.max(1) as f64
    );
    ensure!(
        ended && !snapshot.needs_animation_frame(),
        "output failed to drain"
    );
    // More than one surface budget must make it through. Allow scheduling
    // drops when running concurrently with other hardware tests.
    assert!(completed > 16);
    assert_eq!(snapshot.output.core_video_frames, completed);
    assert_eq!(
        snapshot.output.native_frames,
        if native { completed } else { 0 }
    );
    assert_eq!(snapshot.output.copyback_bytes, 0);
    assert_eq!(snapshot.output.bgra_frames, 0);
    player.backend.stop()?;
    Ok(())
}

#[test]
#[ignore = "requires VideoToolbox, Metal, IOSurface and ffmpeg with libx265"]
fn videotoolbox_hdr_and_edr_match_cpu() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut renderer = MetalRenderer::new_headless(Default::default())?;
    let dims = size(DevicePixels(320), DevicePixels(180));
    for (tag, label, p5) in [
        ("smpte2084", "HDR10 / PQ", false),
        ("arib-std-b67", "HLG", false),
        ("smpte2084", "Dolby Vision P5", true),
    ] {
        let clip = dir.path().join(format!("hdr-{tag}-{p5}.mkv"));
        fixture::hdr_clip(&clip, tag, p5)?;
        let mut player = Player::new()?;
        player.destination = VideoDestination::default();
        player.load(&clip, HardwareDecodeMode::Off)?;
        let PresentedFrame::Bgra(cpu) = player.frame(320, 180)? else {
            bail!("expected CPU HDR reference")
        };
        ensure!(
            player.presenter.snapshot().output.last_signal == Some(label),
            "wanted {label}, got {:?}",
            player.presenter.snapshot().output
        );
        player.destination = VideoDestination::core_video();
        for mode in [
            HardwareDecodeMode::Off,
            HardwareDecodeMode::ForceVideoToolbox,
        ] {
            player.load(&clip, mode)?;
            let mut scene = scene_for(player.frame(320, 180)?)?;
            let color = scene.surfaces[0].video_color.as_ref().unwrap();
            let stats = player.presenter.snapshot().output;
            ensure!(stats.last_signal == Some(label), "{label} {stats:?}");
            assert_eq!(color.dovi.is_some(), p5);
            if !p5 {
                assert_eq!(color.peak_nits, 1200.);
            }
            if mode != HardwareDecodeMode::Off {
                assert!(stats.native_frames > 0);
            }
            assert_eq!(stats.copyback_bytes, 0);
            let sdr = renderer.render_scene_edr(&scene, dims, 1.)?;
            let edr = renderer.render_scene_edr(&scene, dims, 4.)?;
            for x in [64, 240] {
                let pos = (80 * 320 + x) * 4;
                eprintln!(
                    "{mode:?} {label} x={x} SDR={:?} EDR={:?}",
                    &sdr[pos..pos + 3],
                    &edr[pos..pos + 3]
                );
                for ch in 0..3 {
                    assert!(sdr[pos + ch].is_finite() && (0.0..=1.001).contains(&sdr[pos + ch]));
                    let expected = cpu.bytes()[pos + 2 - ch] as f32 / 255.;
                    assert!(
                        (sdr[pos + ch] - expected).abs() < 0.025,
                        "{mode:?} {label}, expected {expected}, actual {}",
                        sdr[pos + ch]
                    );
                    if x == 240 {
                        assert!((1.35..=1.83).contains(&edr[pos + ch]));
                    } else {
                        assert!((edr[pos + ch] - sdr[pos + ch]).abs() < 0.005);
                    }
                }
            }
            if p5 {
                // Exercise non-identity MMR, including a pivot, all three
                // orders and the triple product on a known IPT signal.
                use std::sync::Arc;
                let color = Arc::make_mut(scene.surfaces[0].video_color.as_mut().unwrap());
                let dv = Arc::make_mut(color.dovi.as_mut().unwrap());
                let curve = &mut dv.curves[0];
                curve.count = 2;
                curve.pivots[..3].copy_from_slice(&[0., 0.5, 1023. / 1024.]);
                curve.pieces[0] = Default::default();
                curve.pieces[0].coeff[1] = 1.;
                let piece = &mut curve.pieces[1];
                *piece = Default::default();
                piece.order = 3;
                piece.coeff[1] = 0.6;
                piece.coeff[8] = 0.2;
                piece.coeff[21] = 2.;
                let reference = color.uniforms(true, true, [320, 180], 4.).rgb(
                    [770., 512., 512.].map(|x| x * 64. / 65535.),
                    color.dovi.as_deref(),
                );
                let mapped = renderer.render_scene_edr(&scene, dims, 4.)?;
                let offset = (80 * 320 + 240) * 4;
                assert!(mapped[offset] < edr[offset] - 0.2);
                for (ch, expected) in reference.into_iter().enumerate() {
                    assert!(
                        (mapped[offset + ch] - expected).abs() < 0.025,
                        "{mode:?} MMR channel {ch}, expected {expected}, actual {}",
                        mapped[offset + ch]
                    );
                }
            }
        }
        player.backend.stop()?;
    }
    Ok(())
}
