use super::super::shared_tests::{View, assert_colors, fixture, load, next_frame};
use super::*;
use gpui::{AppContext as _, HeadlessAppContext, px, size};
use gpui_renderer_wgpu::{CosmicTextSystem, WgpuHeadlessRenderer};
use std::{
    process::Command,
    time::{Duration, Instant},
};
use tiny_playback::{BackendControl, PresentedFrame, RenderSize};

// Use TINY_HWDEC=vaapi-vulkan or vulkan to also exercise direct hardware decode.
#[test]
#[ignore = "requires a Vulkan GPU with DMA-BUF and timeline FD support, ffmpeg and libx264"]
fn dma_buf_gpui_playback() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("tiny_playback=info")
        .try_init();
    let (mut cx, window, dest) = test_window();
    let file = fixture();
    let (mut backend, mut presenter) = load(&file);
    let mut tiles = std::collections::HashSet::new();
    let mut distinct = std::collections::HashSet::new();
    for i in 0..24 {
        let size = if i < 16 {
            RenderSize {
                width: 320,
                height: 192,
            }
        } else {
            RenderSize {
                width: 160,
                height: 96,
            }
        };
        let frame = next_frame(&mut backend, &mut presenter, &dest, size);
        let PresentedFrame::DmaBuf(frame) = frame else {
            panic!("unexpected readback at frame {i}")
        };
        if i < 16 {
            tiles.insert(frame.target::<Target>().unwrap().0.tile().texture_id);
        }
        let image = image(frame).unwrap();
        assert_eq!(image.size(0).width.0, size.width as i32);
        assert!(image.as_bytes(0).is_none());
        window
            .update(&mut cx, |view, _, cx| {
                view.frame = Some(image);
                cx.notify();
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, app| window.draw(app).clear(app))
            .unwrap();
        let screen = cx.capture_screenshot(window.into()).unwrap();
        assert_colors(&screen);
        distinct.insert(screen.as_raw().clone());
        if i == 7 {
            backend.pause().unwrap();
            cx.update_window(window.into(), |_, window, app| window.draw(app).clear(app))
                .unwrap();
            assert_eq!(screen, cx.capture_screenshot(window.into()).unwrap());
            presenter.discard_pending_frames();
            backend.seek(2.).unwrap();
            backend.resume().unwrap();
        }
    }
    let output = presenter.snapshot().output;
    assert!(output.dma_buf_frames >= 24, "{output:?}");
    assert!(output.dma_buf_imports <= 6, "{output:?}");
    assert_eq!(output.bgra_bytes, 0, "{output:?}");
    assert!((2..=3).contains(&tiles.len()), "{tiles:?}");
    assert!(distinct.len() > 12, "stale video content");
    // The scene outlives the producer. Keep sampling it after playback shutdown.
    drop(presenter);
    drop(backend);
    let last = cx.capture_screenshot(window.into()).unwrap();
    assert!(distinct.contains(last.as_raw()));
}

#[test]
#[ignore = "requires Vulkan DMA-BUF support, ffmpeg and libx264"]
fn dma_buf_backpressure_and_import_failure_recover_without_losing_a_frame() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // SAFETY: the rejecting sink never imports or accesses the descriptors.
    struct Reject(Arc<AtomicUsize>);
    unsafe impl DmaBufOutput for Reject {
        fn epoch(&self) -> u64 {
            u64::MAX
        }
        unsafe fn import(
            &self,
            _: tiny_playback::DmaBufDescriptor,
            _: u64,
        ) -> Result<Arc<dyn DmaBufTarget>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("synthetic import failure")
        }
    }

    use gpui::PlatformHeadlessRenderer;
    let renderer = WgpuHeadlessRenderer::new().unwrap();
    let atlas = renderer.sprite_atlas();
    let dest = destination(atlas.as_ref()).unwrap();
    let file = fixture();
    let (mut backend, mut presenter) = load(&file);
    let size = RenderSize {
        width: 320,
        height: 192,
    };
    let mut held = Vec::new();
    for _ in 0..3 {
        let frame = next_frame(&mut backend, &mut presenter, &dest, size);
        assert!(matches!(frame, PresentedFrame::DmaBuf(_)));
        held.push(frame);
    }
    assert!(matches!(
        next_frame(&mut backend, &mut presenter, &dest, size),
        PresentedFrame::Bgra(_)
    ));
    // None of the frames were drawn. A skipped frame must be reusable too.
    // The presenter may have prefetched another CPU frame while all
    // three slots were busy. Probe reuse with a fresh request.
    presenter.discard_pending_frames();
    held.pop();
    assert!(matches!(
        next_frame(&mut backend, &mut presenter, &dest, size),
        PresentedFrame::DmaBuf(_)
    ));
    let output = presenter.snapshot().output;
    assert_eq!(output.dma_buf_imports, 3);
    // Counters include prefetched frames, including those discarded above.
    assert!(output.dma_buf_frames >= 4);
    assert!(output.bgra_frames >= 1);
    assert_eq!(output.bgra_bytes, output.bgra_frames * 320 * 192 * 4);
    let attempts = Arc::new(AtomicUsize::new(0));
    let reject = VideoDestination::dma_buf(Reject(attempts.clone()));
    for _ in 0..3 {
        let frame = next_frame(&mut backend, &mut presenter, &reject, size);
        let PresentedFrame::Bgra(image) = frame else {
            panic!("expected CPU fallback")
        };
        assert_eq!(image.size(), size);
    }
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    presenter.discard_pending_frames();
    // A different destination must be probed even if the previous one failed.
    assert!(matches!(
        next_frame(&mut backend, &mut presenter, &dest, size),
        PresentedFrame::DmaBuf(_)
    ));
}

/// Run separately in a graphical session. This exercises native swapchain
/// submissions without forcing a readback between frames.
#[test]
#[ignore = "opens a local GPUI window, requires a Linux display server and Vulkan DMA-BUF"]
fn native_video_window() {
    use gpui::{Application, Bounds, WindowBounds, WindowOptions};

    let file = fixture();
    let painted = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = painted.clone();
    Application::with_platform(gpui_platform::current_platform(false)).run(move |cx| {
        let bounds = Bounds::centered(None, size(px(320.), px(192.)), cx);
        let window = cx.open_window(
            WindowOptions {
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_, cx| {
                cx.new(|_| View {
                    frame: None,
                    painted: counter,
                })
            },
        );
        cx.spawn(async move |cx| {
            let window = window.await.unwrap();
            let (mut backend, mut presenter) = load(&file);
            let start = Instant::now();
            let mut frames = 0;
            while frames < 24 && start.elapsed() < Duration::from_secs(8) {
                cx.background_executor()
                    .timer(Duration::from_millis(5))
                    .await;
                backend.poll_events();
                presenter.prewarm_if_needed();
                window
                    .update(cx, |view, window, cx| {
                        let destination = super::super::video_destination(window);
                        let size = RenderSize {
                            width: 320,
                            height: 192,
                        };
                        if let Some(frame) = presenter.render_frame(size, destination).unwrap() {
                            view.frame = Some(super::super::presented_image(frame).unwrap());
                            frames += 1;
                            cx.notify();
                        }
                    })
                    .unwrap();
            }
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            let output = presenter.snapshot().output;
            eprintln!("Native video output {output:?}");
            assert_eq!(frames, 24);
            assert_eq!(output.bgra_bytes, 0);
            assert!((2..=3).contains(&output.dma_buf_imports));
            drop(presenter);
            drop(backend);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    assert!(
        painted.get() > 12,
        "native window did not paint enough frames"
    );
}

fn test_window() -> (
    HeadlessAppContext,
    gpui::WindowHandle<View>,
    VideoDestination,
) {
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(CosmicTextSystem::new_without_system_fonts("sans-serif")),
        Arc::new(()),
        || Ok(Some(Box::new(WgpuHeadlessRenderer::new()?))),
    );
    let window = cx
        .open_window(size(px(320.), px(192.)), |_, cx| {
            cx.new(|_| View::default())
        })
        .unwrap();
    let dest = cx
        .update_window(window.into(), |_, window, _| {
            destination(window.sprite_atlas()).unwrap()
        })
        .unwrap();
    (cx, window, dest)
}

#[test]
#[ignore = "requires Vulkan DMA-BUF, HEVC Main 10 support, ffmpeg and libx265"]
fn dma_buf_hdr10_matches_cpu_output_and_preserves_overlay() {
    let file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=320x192:rate=24",
        ])
        .args(["-t", "2", "-c:v", "libx265", "-pix_fmt", "yuv420p10le"])
        .args([
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
        ])
        .args([
            "-x265-params",
            "pools=2:log-level=error:hdr10=1:max-cll=1000,400",
        ])
        .arg(file.path())
        .status()
        .unwrap();
    assert!(status.success());
    let (mut cx, window, dest) = test_window();
    let mut screenshot = |dest: &VideoDestination, external: bool| {
        let (mut backend, mut presenter) = load(&file);
        let frame = next_frame(
            &mut backend,
            &mut presenter,
            dest,
            RenderSize {
                width: 320,
                height: 192,
            },
        );
        let image = super::super::presented_image(frame).unwrap();
        assert_eq!(image.is_external(), external);
        window
            .update(&mut cx, |view, _, cx| {
                view.frame = Some(image);
                cx.notify();
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, app| window.draw(app).clear(app))
            .unwrap();
        cx.capture_screenshot(window.into()).unwrap()
    };
    let reference = screenshot(&VideoDestination::default(), false);
    let external = screenshot(&dest, true);
    assert_eq!(reference.dimensions(), external.dimensions());
    assert_eq!(external.get_pixel(4, 4).0, [0, 255, 0, 255]);
    let error = reference
        .as_raw()
        .iter()
        .zip(external.as_raw())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap();
    assert!(error <= 2, "maximum HDR10 pixel difference {error}");
}
