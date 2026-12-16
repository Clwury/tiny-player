//! Exercise the production page, compositor and swapchain with a local clip.
use super::*;
use gpui::{Application, WindowBounds, WindowOptions, size};
use tiny_playback::{HardwareDecodeMode, PlaybackCacheConfig};

fn local_page(url: String, cx: &mut Context<PlaybackPage>) -> PlaybackPage {
    let mut page = PlaybackPage::test_fixture_with_ports(ports_tests::offline_ports(), cx);
    page.reset_fullscreen_controls();
    *page.session.timeline_mut() = PlaybackTimelineState::default();
    let request = BackendLoadRequest {
        url,
        http_headers: Vec::new(),
        content_length: None,
        start_position_seconds: 0.,
        selected_tracks: Default::default(),
        cache_config: PlaybackCacheConfig {
            hardware_decode: HardwareDecodeMode::ForceVaapiVulkan,
            demuxer_cache_wait: false,
            ..Default::default()
        },
    };
    let (video, error) = PlaybackBackendAdapter::start(request, 0.);
    assert_eq!(error, None);
    page.video = video;
    page
}

#[test]
#[ignore = "opens a fullscreen Linux GPUI window, requires TINY_TEST_RENDER_VIDEO and DMA-BUF"]
fn profile_fullscreen_video_page() {
    let path = std::path::PathBuf::from(
        std::env::var_os("TINY_TEST_RENDER_VIDEO").expect("provide a local 8+ second video"),
    )
    .canonicalize()
    .unwrap();
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter("tiny_playback::libplacebo::timing=debug,tiny_player::player::page::video_updates=debug")
        .try_init();
    let result = std::rc::Rc::new(std::cell::Cell::new(false));
    let passed = result.clone();
    Application::with_platform(gpui_platform::current_platform(false))
        .with_assets(crate::assets::ProjectAssets::new())
        .run(move |cx| {
            theme::init(cx);
            let bounds = Bounds::centered(None, size(px(1280.), px(720.)), cx);
            let window = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |_, cx| cx.new(|cx| local_page(path.to_str().unwrap().to_owned(), cx)),
            );
            cx.spawn(async move |cx| {
                let window = window.await.unwrap();
                let start = Instant::now();
                let mut baseline = None;
                let mut switched = None;
                while start.elapsed() < Duration::from_secs(12) {
                    cx.background_executor().timer(Duration::from_millis(100)).await;
                    let Ok((frames, draws, snapshot, fullscreen, size, scale)) =
                        window.update(cx, |page, window, cx| {
                            let snapshot = page.video.presenter_snapshot().unwrap();
                            if switched.is_none() && page.presentation.frame.redraws.frames >= 8 {
                                page.toggle_playback_fullscreen(window, cx);
                                switched = Some((Instant::now(), snapshot.dropped_frames));
                            }
                            let redraws = &page.presentation.frame.redraws;
                            let size = page.presentation.frame.current.as_ref().map(|image| image.size(0));
                            (redraws.frames, redraws.draws, snapshot,
                                window.is_fullscreen(), size, window.scale_factor())
                        }) else { break; };
                    let now = Instant::now();
                    let Some((switch_time, before_switch)) = switched else { continue };
                    if !fullscreen || switch_time.elapsed() < Duration::from_secs(1) {
                        baseline = None;
                        continue;
                    }
                    let (since, first, initial_draws, dropped) =
                        *baseline.get_or_insert((now, frames, draws, snapshot.dropped_frames));
                    let elapsed = now.duration_since(since).as_secs_f64();
                    if elapsed < 5.0 {
                        continue;
                    }
                    let fps = (frames - first) as f64 / elapsed;
                    let hz = (draws - initial_draws) as f64 / elapsed;
                    let drops = snapshot.dropped_frames.saturating_sub(dropped);
                    let switch_drops = dropped.saturating_sub(before_switch);
                    let output = snapshot.output;
                    eprintln!(
                        "FULLSCREEN on_demand={} size={size:?} scale={scale} seconds={elapsed:.3} frames={} fps={fps:.2} redraw_hz={hz:.2} switch_drops={switch_drops} drops={drops} output={output:?}",
                        *ON_DEMAND, frames - first,
                    );
                    passed.set(frames > first && output.dma_buf_frames > 0 && output.bgra_bytes == 0);
                    break;
                }
                cx.update(|cx| cx.quit());
            }).detach();
        });
    assert!(result.get(), "fullscreen DMA-BUF playback did not complete");
}
