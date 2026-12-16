use gpui::{Context, IntoElement, Render, RenderImage, Styled, Window, canvas, px, size};
use std::{
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};
use tiny_playback::{
    BackendControl, BackendEventKind, BackendLoadRequest, FfmpegBackend, HardwareDecodeMode,
    PlaybackCacheConfig, PresentedFrame, RenderSize, VideoDestination, VideoPresenter,
};

#[derive(Default)]
pub(super) struct View {
    pub(super) frame: Option<Arc<RenderImage>>,
    pub(super) painted: std::rc::Rc<std::cell::Cell<usize>>,
}

impl Render for View {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let frame = self.frame.clone();
        let painted = self.painted.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                if let Some(frame) = frame {
                    window
                        .paint_image(bounds, bounds, Default::default(), frame, 0, false)
                        .unwrap();
                    // A foreground layer at the same z order as playback controls.
                    window.paint_quad(gpui::fill(
                        gpui::Bounds::new(bounds.origin, size(px(12.), px(12.))),
                        gpui::rgb(0x00ff00),
                    ));
                    painted.set(painted.get() + 1);
                }
            },
        )
        .size_full()
    }
}

pub(super) fn fixture() -> tempfile::NamedTempFile {
    let file = tempfile::Builder::new().suffix(".mp4").tempfile().unwrap();
    let status =
        Command::new(std::env::var_os("TINY_TEST_FFMPEG").unwrap_or_else(|| "ffmpeg".into()))
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x192:rate=24",
            ])
            .args([
                "-vf",
                concat!(
                    "drawbox=x=0:y=0:w=100:h=100:color=red:t=fill,",
                    "drawbox=x=220:y=0:w=100:h=100:color=blue:t=fill",
                ),
            ])
            .args([
                "-t", "5", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "24",
            ])
            .arg(file.path())
            .status()
            .unwrap();
    assert!(status.success());
    file
}

pub(super) fn load(file: impl AsRef<std::path::Path>) -> (FfmpegBackend, VideoPresenter) {
    let mut backend = FfmpegBackend::new().unwrap();
    let presenter = VideoPresenter::new(backend.video_output()).unwrap();
    backend
        .load(BackendLoadRequest {
            url: file.as_ref().to_str().unwrap().to_owned(),
            http_headers: Vec::new(),
            content_length: None,
            start_position_seconds: 0.0,
            selected_tracks: Default::default(),
            cache_config: PlaybackCacheConfig {
                hardware_decode: HardwareDecodeMode::Off,
                demuxer_cache_wait: false,
                ..Default::default()
            },
        })
        .unwrap();
    (backend, presenter)
}

pub(super) fn next_frame(
    backend: &mut FfmpegBackend,
    presenter: &mut VideoPresenter,
    dest: &VideoDestination,
    size: RenderSize,
) -> PresentedFrame {
    next_frame_observing(backend, presenter, dest, size, |_| {})
}

pub(super) fn next_frame_observing(
    backend: &mut FfmpegBackend,
    presenter: &mut VideoPresenter,
    dest: &VideoDestination,
    size: RenderSize,
    mut observe: impl FnMut(&BackendEventKind),
) -> PresentedFrame {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        for event in backend.poll_events() {
            observe(&event.kind);
            if let BackendEventKind::Fatal(error) | BackendEventKind::LoadFailed(error) = event.kind
            {
                panic!("playback failed: {error}");
            }
        }
        presenter.prewarm_if_needed();
        if let Some(frame) = presenter.render_frame(size, dest.clone()).unwrap() {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "timed out: {:?}",
            presenter.snapshot()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn assert_colors(screen: &image::RgbaImage) {
    assert_eq!(screen.get_pixel(4, 4).0, [0, 255, 0, 255]);
    let [r, g, b, _] = screen.get_pixel(screen.width() / 8, screen.height() / 4).0;
    assert!(r > 200 && g < 40 && b < 40, "expected red: {r} {g} {b}");
    let [r, g, b, _] = screen
        .get_pixel(screen.width() * 7 / 8, screen.height() / 4)
        .0;
    assert!(b > 200 && g < 40 && r < 40, "expected blue: {r} {g} {b}");
}
