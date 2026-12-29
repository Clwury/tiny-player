//! Diagnostic only. A delivery gap measures time between new images accepted
//! by this page, not scanout, decoder drops or a particular cause of a stall.
use super::{PlaybackPage, PlaybackTimelineState, VideoPresenterSnapshot};
use std::time::{Duration, Instant};

const GAP: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct DeliveryLog {
    last: Option<Instant>,
    empty_polls: u64,
    reported: bool,
}

impl DeliveryLog {
    fn sample(&mut self, now: Instant, delivered: bool) -> Option<(Duration, u64)> {
        let elapsed = self.last.map(|last| now.saturating_duration_since(last));
        if !delivered {
            self.last?;
            self.empty_polls = self.empty_polls.saturating_add(1);
        }
        let polls = self.empty_polls;
        let report = delivered || !self.reported;
        if delivered {
            self.last = Some(now);
            self.empty_polls = 0;
            self.reported = false;
        }
        let elapsed = elapsed.filter(|&dt| dt >= GAP && report)?;
        self.reported = !delivered;
        Some((elapsed, polls))
    }
}

fn active(timeline: &PlaybackTimelineState, switching: bool) -> bool {
    timeline.loaded
        && !timeline.ended
        && !timeline.user_paused
        && timeline.pending_seek_position.is_none()
        && !switching
}

impl PlaybackPage {
    pub(super) fn observe_delivery(&mut self, delivered: bool, snapshot: &VideoPresenterSnapshot) {
        let log = &mut self.presentation.frame.delivery;
        let timeline = self.session.timeline();
        if !tracing::event_enabled!(tracing::Level::DEBUG)
            || !active(timeline, self.session.queue.view_model().loading)
        {
            *log = DeliveryLog::default();
            return;
        }
        let Some((gap, empty_polls)) = log.sample(Instant::now(), delivered) else {
            return;
        };
        tracing::debug!(
            elapsed_ms = gap.as_secs_f64() * 1000., delivered, empty_polls,
            buffering = timeline.buffering, cache_pause = timeline.paused_for_cache,
            output_rebuffering = timeline.output_rebuffering, rate = self.session.controls_view().rate,
            queued = snapshot.queued, rendering = snapshot.rendering, ready = snapshot.ready,
            pending = snapshot.pending_render_requests, dropped_total = snapshot.dropped_frames,
            last_render_ms = snapshot.last_render_ms, blocked_on = ?snapshot.blocked_on,
            "video delivery gap"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_wait_and_ordinary_frames_are_silent_then_report_once_and_on_return() {
        let mut log = DeliveryLog::default();
        let start = Instant::now();
        let mut poll = |ms, frame| log.sample(start + Duration::from_millis(ms), frame);
        assert_eq!(poll(0, false), None);
        assert_eq!(poll(5000, true), None);
        assert_eq!(poll(5040, true), None);
        assert_eq!(poll(5539, false), None);
        assert_eq!(poll(5540, false), Some((GAP, 2)));
        assert_eq!(poll(6200, false), None);
        assert_eq!(poll(6956, true), Some((Duration::from_millis(1916), 3)));
        assert_eq!(poll(6976, true), None);
        // If the page itself did not poll, the next delivery still exposes the gap.
        assert_eq!(poll(8000, true), Some((Duration::from_millis(1024), 0)));
    }

    #[test]
    fn keep_cache_waits_observable_but_exclude_user_pause_seek_end_and_switch() {
        let mut t = PlaybackTimelineState {
            loaded: true,
            paused: true,
            user_paused: false,
            paused_for_cache: true,
            buffering: true,
            output_rebuffering: true,
            ..Default::default()
        };
        assert!(active(&t, false));
        assert!(!active(&t, true));
        t.user_paused = true;
        assert!(!active(&t, false));
        t.user_paused = false;
        t.pending_seek_position = Some(1.);
        assert!(!active(&t, false));
        t.pending_seek_position = None;
        t.ended = true;
        assert!(!active(&t, false));
    }
}
