use super::super::shared_tests::{
    View, assert_colors, fixture, load, next_frame, next_frame_observing,
};
use super::*;
use gpui::{AppContext as _, HeadlessAppContext, px, size};
use gpui_renderer_wgpu::{CosmicTextSystem, WgpuHeadlessRenderer};
use std::{
    process::Command,
    time::{Duration, Instant},
};
use tiny_playback::{BackendControl, PresentedFrame, RenderSize};

fn log_render_timings() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("tiny_playback=info,tiny_playback::libplacebo::timing=debug")
        .try_init();
}

// Use TINY_HWDEC=vaapi-vulkan or vulkan to also exercise direct hardware decode.
#[test]
#[ignore = "requires a Vulkan GPU with DMA-BUF and timeline FD support, ffmpeg and libx264"]
fn dma_buf_gpui_playback() {
    log_render_timings();
    let (mut cx, window, dest) = test_window(320., 192.);
    let file = fixture();
    let (mut backend, mut presenter) = load(&file);
    let mut tiles = std::collections::HashSet::new();
    let mut distinct = std::collections::HashSet::new();
    let resizing = dest.clone().during_resize();
    let mut reused = false;
    let mut retained = None;
    for i in 0..24 {
        let size = if (12..18).contains(&i) {
            RenderSize {
                width: 160,
                height: 96,
            }
        } else {
            RenderSize {
                width: 320,
                height: 192,
            }
        };
        let destination = if matches!(i, 10 | 11 | 16 | 17) {
            &resizing
        } else {
            &dest
        };
        let frame = next_frame(&mut backend, &mut presenter, destination, size);
        let PresentedFrame::DmaBuf(frame) = frame else {
            panic!("unexpected readback at frame {i}")
        };
        let tile = frame
            .target::<Target>()
            .unwrap()
            .ready
            .get()
            .unwrap()
            .tile()
            .texture_id;
        if i < 12 {
            tiles.insert(tile);
        } else if i >= 18 {
            reused |= tiles.contains(&tile);
            if let Some((leased, _)) = &retained {
                assert_ne!(&tile, leased, "overwrote an outstanding scene lease");
            }
        }
        let image = image(frame).unwrap();
        assert_eq!(image.size(0).width.0, size.width as i32);
        assert!(image.as_bytes(0).is_none());
        if i == 11 {
            retained = Some((tile, image.clone()));
        }
        if i == 18 {
            retained = None;
        }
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
    assert!(reused, "returning to the first size lost the imported pool");
    assert!(distinct.len() > 12, "stale video content");
    // The scene outlives the producer. Keep sampling it after playback shutdown.
    drop(presenter);
    drop(backend);
    let last = cx.capture_screenshot(window.into()).unwrap();
    assert!(distinct.contains(last.as_raw()));
}

#[test]
#[ignore = "requires Vulkan DMA-BUF support, ffmpeg and libx264"]
fn dma_buf_eviction_keeps_an_old_scene_drawable_after_shutdown() {
    let (mut cx, window, dest) = test_window(320., 192.);
    let file = fixture();
    let (mut backend, mut presenter) = load(&file);
    let resizing = dest.clone().during_resize();
    let mut original = None;
    // Exceed the three spare pools, then replace the active pool without
    // a resize hint. Never draw the first image until its producer is gone.
    for i in 0..8 {
        let size = RenderSize {
            width: 320 - 10 * i,
            height: 192 - 6 * i,
        };
        let destination = if i < 6 { &resizing } else { &dest };
        // A second import at the previous size may already be in flight.
        let image = (0..2)
            .find_map(|_| {
                let PresentedFrame::DmaBuf(frame) =
                    next_frame(&mut backend, &mut presenter, destination, size)
                else {
                    panic!("unexpected readback at size {size:?}")
                };
                let image = image(frame).unwrap();
                (image.size(0).width.0 == size.width as i32).then_some(image)
            })
            .expect("never received the new size");
        if i == 0 {
            original = Some(image);
        }
    }
    assert_eq!(presenter.snapshot().output.bgra_bytes, 0);
    drop(presenter);
    drop(backend);
    window
        .update(&mut cx, |view, _, cx| {
            view.frame = original;
            cx.notify();
        })
        .unwrap();
    cx.update_window(window.into(), |_, window, app| window.draw(app).clear(app))
        .unwrap();
    assert_colors(&cx.capture_screenshot(window.into()).unwrap());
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
                            view.frame = Some(
                                super::super::presented_image(frame)
                                    .unwrap()
                                    .into_image()
                                    .unwrap(),
                            );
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

fn test_window(
    width: f32,
    height: f32,
) -> (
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
        .open_window(size(px(width), px(height)), |_, cx| {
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

fn hdr10_fixture(source: &str, seconds: &str) -> tempfile::NamedTempFile {
    let file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", source])
        .args([
            "-t",
            seconds,
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p10le",
        ])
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
            // Preserve the PQ and BT.2020 tags in the HEVC bitstream even
            // when the source filter supplies unspecified color metadata.
            concat!(
                "pools=2:log-level=error:hdr10=1:max-cll=1000,400:",
                "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc"
            ),
        ])
        .arg(file.path())
        .status()
        .unwrap();
    assert!(status.success());
    file
}

// Keep the consumer size fixed to isolate the producer's output resolution.
// Avoid synchronous screenshots between frames, which would drain the GPU.
#[test]
#[ignore = "profiles 4K HDR10 scaling on a Vulkan DMA-BUF GPU, requires ffmpeg and libx265"]
fn profile_video_render_stages() {
    log_render_timings();
    let generated;
    let file = match std::env::var_os("TINY_TEST_RENDER_VIDEO") {
        Some(path) => std::path::PathBuf::from(path).canonicalize().unwrap(),
        None => {
            generated = hdr10_fixture("smptebars=size=3840x2160:rate=24000/1001", "10");
            generated.path().to_owned()
        }
    };
    let (mut cx, window, dest) = test_window(2560., 1440.);
    let (mut backend, mut presenter) = load(&file);
    for (width, height) in [(1280, 720), (2560, 1440), (1280, 720)] {
        let size = RenderSize { width, height };
        for _ in 0..36 {
            let frame = next_frame(&mut backend, &mut presenter, &dest, size);
            let PresentedFrame::DmaBuf(frame) = frame else {
                panic!("unexpected CPU readback at {size:?}");
            };
            let image = image(frame).unwrap();
            window
                .update(&mut cx, |view, _, cx| {
                    view.frame = Some(image);
                    cx.notify();
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, app| window.draw(app).clear(app))
                .unwrap();
        }
        eprintln!("Requested {size:?}, output {:?}", presenter.snapshot());
    }
    assert_eq!(presenter.snapshot().output.bgra_frames, 0);
}

#[test]
#[ignore = "requires Vulkan DMA-BUF, HEVC Main 10 support, ffmpeg and libx265"]
fn dma_buf_hdr10_matches_cpu_output_and_preserves_overlay() {
    log_render_timings();
    let file = hdr10_fixture("smptebars=size=320x192:rate=24", "2");
    let (mut cx, window, dest) = test_window(320., 192.);
    let mut screenshot = |dest: &VideoDestination, external: bool| {
        let (mut backend, mut presenter) = load(&file);
        let mut hdr10 = false;
        let frame = next_frame_observing(
            &mut backend,
            &mut presenter,
            dest,
            RenderSize {
                width: 320,
                height: 192,
            },
            |event| {
                if let tiny_playback::BackendEventKind::PlaybackInfoChanged(Some(info)) = event {
                    hdr10 = info.color_primaries.as_deref() == Some("bt2020")
                        && info.color_transfer.as_deref() == Some("smpte2084");
                }
            },
        );
        assert!(hdr10, "HDR10 fixture must reach the decoder as BT.2020 PQ");
        let image = super::super::presented_image(frame)
            .unwrap()
            .into_image()
            .unwrap();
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

#[test]
#[ignore = "requires Vulkan DMA-BUF support, ffmpeg and libx264"]
fn dma_buf_delayed_import_preserves_order_and_recovers_on_discard_and_error() {
    use gpui::PlatformHeadlessRenderer;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    #[derive(Default)]
    struct Gate {
        submitted: AtomicUsize,
        dropped: AtomicUsize,
        action: AtomicUsize,
    }
    struct Delayed(Output, Arc<Gate>);
    struct GatedTexture {
        inner: Arc<dyn DmaBufTarget>,
        index: usize,
        gate: Arc<Gate>,
    }

    // SAFETY: the real sink retains ownership of both FDs and the timeline.
    // The gate can delay or reject publication, never bypass acquisition.
    unsafe impl DmaBufOutput for Delayed {
        fn epoch(&self) -> u64 {
            self.0.epoch()
        }
        unsafe fn import(
            &self,
            desc: tiny_playback::DmaBufDescriptor,
            ready: u64,
        ) -> Result<Arc<dyn DmaBufTarget>> {
            let inner = unsafe { self.0.import(desc, ready)? };
            Ok(Arc::new(GatedTexture {
                inner,
                index: self.1.submitted.fetch_add(1, SeqCst),
                gate: self.1.clone(),
            }))
        }
    }

    // SAFETY: only the inner sink can transfer or expose the image.
    unsafe impl DmaBufTarget for GatedTexture {
        fn poll_import(&self) -> Result<bool> {
            match self.gate.action.load(SeqCst) {
                0 => Ok(false),
                1 => self.inner.poll_import(),
                _ => anyhow::bail!("injected asynchronous import failure"),
            }
        }
        fn release(&mut self, done: u64) -> Result<()> {
            Arc::get_mut(&mut self.inner).unwrap().release(done)
        }
        fn acquire(&mut self, ready: u64) -> Result<()> {
            Arc::get_mut(&mut self.inner).unwrap().acquire(ready)
        }
    }
    impl Drop for GatedTexture {
        fn drop(&mut self) {
            self.gate.dropped.fetch_add(1, SeqCst);
        }
    }

    let renderer = WgpuHeadlessRenderer::new().unwrap();
    let atlas = renderer.sprite_atlas();
    let atlas = (atlas.as_ref() as &dyn Any)
        .downcast_ref::<WgpuAtlas>()
        .unwrap();
    let size = RenderSize {
        width: 320,
        height: 192,
    };
    let file = fixture();
    for action in 0..3 {
        let gate = Arc::new(Gate::default());
        let dest =
            VideoDestination::dma_buf(Delayed(Output(atlas.dma_buf_importer()), gate.clone()));
        let (mut backend, mut presenter) = load(&file);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            backend.poll_events();
            presenter.prewarm_if_needed();
            assert!(
                presenter
                    .render_frame(size, dest.clone())
                    .unwrap()
                    .is_none()
            );
            let state = presenter.snapshot();
            assert!(
                !state.ready && state.output.dma_buf_frames == 0 && state.output.bgra_frames == 0
            );
            if gate.submitted.load(SeqCst) == 2 && state.pending_render_requests == 2 {
                break;
            }
            assert!(Instant::now() < deadline, "render worker stalled {state:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
        gate.action.store(action, SeqCst);
        match action {
            0 => {
                // Seek while both HAL images are still pending. Both slots
                // must retire even when neither image was ever drawn.
                presenter.discard_pending_frames();
                while gate.dropped.load(SeqCst) < 2 {
                    assert!(Instant::now() < deadline, "discard did not release imports");
                    std::thread::sleep(Duration::from_millis(2));
                }
                gate.action.store(1, SeqCst);
                let PresentedFrame::DmaBuf(frame) =
                    next_frame(&mut backend, &mut presenter, &dest, size)
                else {
                    panic!("unexpected fallback after discard")
                };
                assert!(frame.target::<GatedTexture>().unwrap().index >= 2);
            }
            1 => {
                for expected in 0..2 {
                    let PresentedFrame::DmaBuf(frame) =
                        next_frame(&mut backend, &mut presenter, &dest, size)
                    else {
                        panic!("unexpected fallback during import")
                    };
                    assert_eq!(frame.target::<GatedTexture>().unwrap().index, expected);
                }
            }
            _ => {
                for _ in 0..3 {
                    let PresentedFrame::Bgra(image) =
                        next_frame(&mut backend, &mut presenter, &dest, size)
                    else {
                        panic!("expected same-frame BGRA fallback")
                    };
                    assert_eq!(image.size(), size);
                }
                assert_eq!(gate.submitted.load(SeqCst), 2);
                assert_eq!(presenter.snapshot().output.dma_buf_frames, 0);
            }
        }
    }
}
