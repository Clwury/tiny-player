use super::super::shared_tests::{View, assert_colors, fixture, load, next_frame};
use super::*;
use gpui::{AppContext as _, Application, Bounds, WindowBounds, WindowOptions, px, size};
use std::sync::atomic::{AtomicUsize, Ordering};
use tiny_playback::{BackendControl, PresentedFrame};

struct Reject(Arc<AtomicUsize>);

// SAFETY: this test allocator rejects every request without exporting handles.
unsafe impl Win32Output for Reject {
    fn epoch(&self) -> u64 {
        u64::MAX
    }

    fn allocate(&self, _: RenderSize, _: [u8; 8]) -> Result<Win32Allocation> {
        self.0.fetch_add(1, Ordering::Relaxed);
        anyhow::bail!("incompatible adapter")
    }
}

#[test]
#[ignore = "opens a native D3D11 window, requires Vulkan Win32 sharing and ffmpeg with libx264"]
fn win32_shared_video_window() {
    let file = fixture();
    let completed = std::rc::Rc::new(std::cell::Cell::new(false));
    let success = completed.clone();
    Application::with_platform(gpui_platform::current_platform(false)).run(move |cx| {
        let bounds = Bounds::centered(None, size(px(320.), px(192.)), cx);
        let window = cx.open_window(
            WindowOptions {
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|_| View::default()),
        );
        cx.spawn(async move |cx| {
            let window = window.await.unwrap();
            let dest = window
                .update(cx, |_, window, _| {
                    destination(window.sprite_atlas()).expect("D3D11 shared fences unavailable")
                })
                .unwrap();
            let (mut backend, mut presenter) = load(&file);
            let full = RenderSize {
                width: 320,
                height: 192,
            };
            let mut distinct = std::collections::HashSet::new();
            for i in 0..24 {
                if i == 16 {
                    // Exclude any pending result from the previous resolution.
                    presenter.discard_pending_frames();
                }
                let size = if i < 16 {
                    full
                } else {
                    RenderSize {
                        width: 160,
                        height: 96,
                    }
                };
                let frame = next_frame(&mut backend, &mut presenter, &dest, size);
                let PresentedFrame::Win32(frame) = frame else {
                    panic!(
                        "unexpected BGRA output at frame {i}: {:?}",
                        presenter.snapshot().output
                    );
                };
                let image = image(frame).unwrap();
                assert!(image.is_external() && image.as_bytes(0).is_none());
                assert_eq!(image.size(0).width.0, size.width as i32);
                window
                    .update(cx, |view, _, cx| {
                        view.frame = Some(image);
                        cx.notify();
                    })
                    .unwrap();
                let screen = cx
                    .update_window(window.into(), |_, window, app| {
                        window.draw(app).clear(app);
                        window.render_to_image().unwrap()
                    })
                    .unwrap();
                assert_colors(&screen);
                if i == 7 {
                    backend.pause().unwrap();
                    let again = window
                        .update(cx, |_, window, _| window.render_to_image().unwrap())
                        .unwrap();
                    assert_eq!(screen, again);
                    presenter.discard_pending_frames();
                    backend.seek(2.).unwrap();
                    backend.resume().unwrap();
                }
                distinct.insert(screen.into_raw());
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(2))
                    .await;
            }
            let stats = presenter.snapshot().output;
            eprintln!("Win32 video output {stats:?}");
            assert_eq!(stats.last_output, Some("D3D11"));
            if std::env::var("TINY_HWDEC").as_deref() == Ok("force-vulkan") {
                assert_eq!(stats.last_input, Some("Vulkan"));
            }
            assert!(stats.win32_frames >= 24);
            assert_eq!(stats.bgra_bytes, 0);
            assert!((2..=6).contains(&stats.win32_imports), "{stats:?}");
            assert!(distinct.len() > 12, "stale video frames");

            // Hold three unseen frames at a different resolution. The fourth
            // must fall back, then reuse a released slot without waiting on a draw.
            presenter.discard_pending_frames();
            let mut held = Vec::new();
            for _ in 0..3 {
                let frame = next_frame(&mut backend, &mut presenter, &dest, full);
                assert!(matches!(frame, PresentedFrame::Win32(_)));
                held.push(frame);
            }
            assert!(matches!(
                next_frame(&mut backend, &mut presenter, &dest, full),
                PresentedFrame::Bgra(_)
            ));
            // The presenter may have prefetched another CPU frame while all
            // three slots were busy. Probe reuse with a fresh request.
            presenter.discard_pending_frames();
            held.pop();
            let imports = presenter.snapshot().output.win32_imports;
            assert!(matches!(
                next_frame(&mut backend, &mut presenter, &dest, full),
                PresentedFrame::Win32(_)
            ));
            assert_eq!(presenter.snapshot().output.win32_imports, imports);
            drop(held);

            let attempts = Arc::new(AtomicUsize::new(0));
            let reject = VideoDestination::win32(Reject(attempts.clone()));
            for _ in 0..3 {
                assert!(matches!(
                    next_frame(&mut backend, &mut presenter, &reject, full),
                    PresentedFrame::Bgra(_)
                ));
            }
            assert_eq!(attempts.load(Ordering::Relaxed), 1);
            presenter.discard_pending_frames();
            assert!(matches!(
                next_frame(&mut backend, &mut presenter, &dest, full),
                PresentedFrame::Win32(_)
            ));
            drop(presenter);
            drop(backend);
            // The old scene owns the D3D11 resource even after Vulkan teardown.
            let last = window
                .update(cx, |_, window, _| window.render_to_image().unwrap())
                .unwrap();
            assert!(distinct.contains(last.as_raw()));
            success.set(true);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    assert!(completed.get());
}
