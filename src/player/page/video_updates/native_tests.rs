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
        std::env::var_os("TINY_TEST_RENDER_VIDEO")
            .expect("provide a local video long enough for the requested cycles"),
    )
    .canonicalize()
    .unwrap();
    let switches = std::env::var("TINY_TEST_FULLSCREEN_SWITCHES")
        .ok()
        .map(|s| s.parse::<u32>().expect("invalid fullscreen switch count"))
        .unwrap_or(1);
    assert!((1..=30).contains(&switches));
    let seconds = std::env::var("TINY_TEST_FULLSCREEN_SECONDS")
        .ok()
        .map(|s| s.parse::<u64>().expect("invalid fullscreen duration"))
        .unwrap_or(5);
    assert!((1..=600).contains(&seconds));
    let warmup = std::env::var("TINY_TEST_FULLSCREEN_WARMUP_MS")
        .ok()
        .map(|s| s.parse::<u64>().expect("invalid fullscreen warmup"))
        .unwrap_or(2000);
    assert!(warmup <= 60_000);
    let native = std::env::var("TINY_PLAYER_DMABUF_SCALING").as_deref() == Ok("native");
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(concat!(
            "tiny_playback::libplacebo::timing=debug,",
            "tiny_playback::libplacebo::output::linux::retirement=debug,",
            "tiny_playback::libplacebo::scaling=debug,",
            "tiny_playback::video_presenter=debug,",
            "tiny_player::player::page::video_updates=debug,",
            "tiny_playback::backend::ffmpeg::playback_loop::video_output_gate=debug",
        ))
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
                let mut count = 0;
                let mut windowed_since = start;
                let mut last_exit_drops = None;
                let mut transition_drops = 0;
                while start.elapsed() < Duration::from_secs(12 + warmup / 1000 + seconds + u64::from(switches) * 5) {
                    cx.background_executor().timer(Duration::from_millis(100)).await;
                    let Ok((frames, draws, snapshot, fullscreen, size, target, scale)) =
                        window.update(cx, |page, window, cx| {
                            let snapshot = page.video.presenter_snapshot().unwrap();
                            if switched.is_none()
                                && !window.is_fullscreen()
                                && page.presentation.frame.redraws.frames >= 8
                                && windowed_since.elapsed() >= Duration::from_millis(if count == 0 { warmup } else { 2000 })
                            {
                                if count == 0 {
                                    eprintln!("STARTUP frames={} drops={}", page.presentation.frame.redraws.frames, snapshot.dropped_frames);
                                }
                                if let Some(before_exit) = last_exit_drops.take() {
                                    eprintln!("WINDOWED cycle={count} exit_drops={}",
                                        snapshot.dropped_frames.saturating_sub(before_exit));
                                }
                                count += 1;
                                page.toggle_playback_fullscreen(window, cx);
                                switched = Some((Instant::now(), snapshot.dropped_frames,
                                    page.presentation.frame.redraws.frames));
                            }
                            let redraws = &page.presentation.frame.redraws;
                            let size = page.presentation.frame.current.as_ref().map(|VisibleFrame::Image(image)| image.size(0));
                            let target = page.presentation.frame.viewport_bounds
                                .zip(page.presentation.frame.source_size)
                                .and_then(|(bounds, source)| render_output_size(window, bounds, source));
                            (redraws.frames, redraws.draws, snapshot,
                                window.is_fullscreen(), size, target, window.scale_factor())
                        }) else { break; };
                    let now = Instant::now();
                    let Some((switch_time, before_switch, first_frame)) = switched else { continue };
                    if !fullscreen || switch_time.elapsed() < Duration::from_secs(1) {
                        baseline = None;
                        continue;
                    }
                    if baseline.is_none() {
                        let new_frames = frames - first_frame;
                        let switch_drops = snapshot.dropped_frames.saturating_sub(before_switch);
                        transition_drops += switch_drops;
                        eprintln!("TRANSITION cycle={count} size={size:?} ms={:.2} new_frames={new_frames} switch_drops={switch_drops} output={:?}",
                            switch_time.elapsed().as_secs_f64() * 1000., snapshot.output);
                        if new_frames == 0 {
                            break;
                        }
                        if count < switches {
                            window.update(cx, |page, window, cx| page.toggle_playback_fullscreen(window, cx)).unwrap();
                            last_exit_drops = Some(snapshot.dropped_frames);
                            switched = None;
                            windowed_since = Instant::now();
                            continue;
                        }
                    }
                    let (since, first, initial_draws, dropped) =
                        *baseline.get_or_insert((now, frames, draws, snapshot.dropped_frames));
                    let elapsed = now.duration_since(since).as_secs_f64();
                    if elapsed < seconds as f64 {
                        continue;
                    }
                    let fps = (frames - first) as f64 / elapsed;
                    let hz = (draws - initial_draws) as f64 / elapsed;
                    let drops = snapshot.dropped_frames.saturating_sub(dropped);
                    let switch_drops = dropped.saturating_sub(before_switch);
                    let output = snapshot.output;
                    eprintln!(
                        "FULLSCREEN on_demand={} size={size:?} target={target:?} scale={scale} seconds={elapsed:.3} frames={} fps={fps:.2} redraw_hz={hz:.2} switch_drops={switch_drops} drops={drops} transition_drops={transition_drops} output={output:?}",
                        *ON_DEMAND, frames - first,
                    );
                    let at_target = size.zip(target).is_some_and(|(actual, target)| {
                        actual.width.0 as u32 == target.width && actual.height.0 as u32 == target.height
                    });
                    passed.set(frames > first && output.dma_buf_frames > 0 && output.bgra_bytes == 0
                        && (!native || at_target));
                    break;
                }
                cx.update(|cx| cx.quit());
            }).detach();
        });
    assert!(result.get(), "fullscreen DMA-BUF playback did not complete");
}
