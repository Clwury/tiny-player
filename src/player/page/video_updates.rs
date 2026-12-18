//! Drive the presenter independently of GPUI's refresh rate.
use super::*;
use std::{sync::LazyLock, time::Instant};

static ON_DEMAND: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("TINY_PLAYER_ON_DEMAND").is_none_or(|v| v != "0"));

// Control events (e.g. end of stream, subtitles or a failed load) and a
// debounced seek can be due even if the decoder never queues another frame.
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Default)]
pub(super) struct Redraws {
    last: Option<VisibleFrameId>,
    draws: u64,
    frames: u64,
    baseline: Option<(Instant, u64, u64)>,
}

impl Redraws {
    // Count images actually included in a page render. A worker result can be
    // superseded before the next display refresh. This is not a scanout count.
    pub(super) fn record(&mut self, frame: Option<&VisibleFrame>) {
        let id = frame.map(VisibleFrame::id);
        self.frames += u64::from(id.is_some() && id != self.last);
        self.last = id;
        self.draws += 1;
        if !tracing::event_enabled!(tracing::Level::DEBUG) {
            self.baseline = None;
            return;
        }
        let now = Instant::now();
        let (start, draws, frames) = *self.baseline.get_or_insert((now, self.draws, self.frames));
        let elapsed = now.duration_since(start).as_secs_f64();
        if elapsed >= 2.0 {
            tracing::debug!(
                on_demand = *ON_DEMAND,
                redraws = self.draws - draws,
                new_frames = self.frames - frames,
                redraw_hz = (self.draws - draws) as f64 / elapsed,
                video_fps = (self.frames - frames) as f64 / elapsed,
                "video page redraws"
            );
            self.baseline = Some((now, self.draws, self.frames));
        }
    }
}

pub(super) struct VideoUpdates {
    active: bool,
    _delivery: gpui::Task<()>,
}

impl PlaybackPage {
    pub(super) fn schedule_video_updates(
        &mut self,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !*ON_DEMAND {
            if active {
                window.request_animation_frame();
            }
            return;
        }

        if !self.video.has_backend() || self.playback_reporting_closed() {
            self.video_updates = None;
            return;
        }
        if self
            .video_updates
            .as_ref()
            .is_some_and(|updates| updates.active == active)
        {
            return;
        }
        let Some(receiver) = self.video.video_wakeups() else {
            return;
        };
        tracing::debug!(active, "subscribed to on-demand video updates");
        let delivery = cx.spawn_in(window, async move |page, cx| {
            loop {
                let wake = receiver.recv();
                let result = if active {
                    let timer = cx.background_executor().timer(CONTROL_POLL_INTERVAL);
                    futures_lite::future::or(wake, async move {
                        timer.await;
                        Ok(())
                    })
                    .await
                } else {
                    // A paused page still accepts a late render result. Cache
                    // polling has its own session-scoped, slower timer.
                    wake.await
                };
                if result.is_err()
                    || page
                        .update_in(cx, |page, window, cx| page.pump_video(window, cx))
                        .is_err()
                {
                    break;
                }
            }
        });
        self.video_updates = Some(VideoUpdates {
            active,
            _delivery: delivery,
        });
    }

    pub(super) fn pump_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.playback_reporting_closed() {
            return;
        }
        let image = self.presentation.frame.current_id();
        let status = self.current_status();
        if self.poll_backend(window, cx)
            || image != self.presentation.frame.current_id()
            || status != self.current_status()
        {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux"))]
mod native_tests;
