use tiny_playback::{BackendControl, BackendEvent, FfmpegBackend, Result};

// Use the engine's mode-aware command dispatch directly.
impl super::PlaybackDriver for FfmpegBackend {
    fn command(&mut self, command: tiny_playback::BackendCommand) -> Result<()> {
        BackendControl::command(self, command)
    }
    fn poll_events(&mut self) -> Vec<BackendEvent> {
        // FFmpeg filters stale worker session IDs before returning these events.
        BackendControl::poll_events(self)
    }
    fn presented_position_seconds(&self) -> Option<f64> {
        FfmpegBackend::presented_position_seconds(self)
    }
    fn create_presenter(&self) -> anyhow::Result<Box<dyn super::FramePresenter>> {
        Ok(Box::new(tiny_playback::VideoPresenter::new(
            self.video_output(),
        )?))
    }
}

impl super::FramePresenter for tiny_playback::VideoPresenter {
    fn set_wakeup(&mut self, sender: async_channel::Sender<()>) {
        self.set_wakeup(move || {
            let _ = sender.try_send(());
        });
    }
    fn prewarm(&mut self) {
        self.prewarm_if_needed();
    }
    #[cfg(target_os = "linux")]
    fn prewarm_copyback(
        &mut self,
        info: &tiny_playback::PlaybackVideoInfo,
        target: tiny_playback::RenderSize,
    ) {
        tiny_playback::VideoPresenter::prewarm_copyback(self, info, target);
    }
    fn render(
        &mut self,
        size: tiny_playback::RenderSize,
        destination: tiny_playback::VideoDestination,
    ) -> anyhow::Result<Option<tiny_playback::PresentedFrame>> {
        self.render_frame(size, destination)
    }
    fn discard_pending(&mut self) {
        self.discard_pending_frames();
    }
    fn snapshot(&self) -> tiny_playback::VideoPresenterSnapshot {
        self.snapshot()
    }
}
