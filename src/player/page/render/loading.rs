use super::{PlaybackStatus, PlaybackTimelineState};
use std::time::Instant;

/// All reasons contributing to the visible loader at the same time. Do not
/// retain errors or media identity in the diagnostic state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::player::page) struct LoadingReasons {
    pub(super) switching_episode: bool,
    pub(super) missing_frame: bool,
    pub(super) buffering: bool,
    pub(super) seek: bool,
    pub(super) cache: bool,
    pub(super) output: bool,
}

impl LoadingReasons {
    pub(super) fn from_timeline(
        timeline: &PlaybackTimelineState,
        has_visible_frame: bool,
        switching_episode: bool,
    ) -> Self {
        let active = !timeline.ended;
        let playing = active && !timeline.user_paused;
        Self {
            switching_episode,
            missing_frame: active && !has_visible_frame,
            buffering: active && timeline.buffering,
            seek: active
                && timeline.pending_seek_position.is_some()
                && !timeline.pending_seek_keeps_frame,
            cache: playing && timeline.paused_for_cache,
            output: playing && timeline.output_rebuffering,
        }
    }
}

#[derive(Default)]
pub(in crate::player::page) struct LoadingLog {
    pub(in crate::player::page) current: Option<(LoadingReasons, Instant)>,
}

impl LoadingLog {
    pub(in crate::player::page) fn observe(&mut self, status: Option<&PlaybackStatus>) {
        let reasons = match status {
            Some(PlaybackStatus::Loading(reasons)) => Some(*reasons),
            _ => None,
        };
        if self.current.map(|(previous, _)| previous) == reasons {
            return;
        }
        let now = Instant::now();
        let previous = self.current.take();
        self.current = reasons.map(|reasons| (reasons, now));
        tracing::debug!(
            ?reasons,
            previous = ?previous.map(|(reasons, _)| reasons),
            previous_ms = ?previous.map(|(_, since)| now.saturating_duration_since(since).as_secs_f64() * 1000.0),
            showing_error = matches!(status, Some(PlaybackStatus::Error(_))),
            "playback loader changed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::playback_status;
    use super::*;

    #[test]
    fn loading_reasons_preserve_all_existing_display_combinations() {
        for mask in 0_u16..1024 {
            let bit = |n: u32| mask & (1 << n) != 0;
            let timeline = PlaybackTimelineState {
                pending_seek_position: bit(0).then_some(10.0),
                pending_seek_keeps_frame: bit(1),
                paused_for_cache: bit(2),
                user_paused: bit(3),
                output_rebuffering: bit(4),
                ended: bit(5),
                buffering: bit(6),
                ..Default::default()
            };
            let error = bit(7).then_some("failure");
            let frame = bit(8);
            let switching = bit(9);
            let status = playback_status(&timeline, frame, switching, error);
            let show = switching
                || (!timeline.ended
                    && (timeline.buffering
                        || (timeline.pending_seek_position.is_some()
                            && !timeline.pending_seek_keeps_frame)
                        || ((timeline.paused_for_cache || timeline.output_rebuffering)
                            && !timeline.user_paused)
                        || !frame));
            match status {
                Some(PlaybackStatus::Loading(_)) => assert!(show && error.is_none(), "{mask}"),
                Some(PlaybackStatus::Error(message)) => assert_eq!(error, Some(message.as_ref())),
                None => assert!(!show && error.is_none(), "{mask}"),
            }
        }
    }

    #[test]
    fn overlapping_waits_keep_their_own_reasons_and_clear_on_error() {
        let mut log = LoadingLog::default();
        let mut timeline = PlaybackTimelineState {
            user_paused: false,
            output_rebuffering: true,
            paused_for_cache: true,
            buffering: true,
            ..Default::default()
        };
        let status = playback_status(&timeline, true, false, None);
        log.observe(status.as_ref());
        let first = log.current.unwrap();
        assert_eq!(
            first.0,
            LoadingReasons {
                output: true,
                cache: true,
                buffering: true,
                ..Default::default()
            }
        );
        log.observe(status.as_ref());
        assert_eq!(log.current, Some(first));
        timeline.user_paused = true;
        log.observe(playback_status(&timeline, true, false, None).as_ref());
        assert_eq!(
            log.current.unwrap().0,
            LoadingReasons {
                buffering: true,
                ..Default::default()
            }
        );
        log.observe(playback_status(&timeline, true, false, Some("failed")).as_ref());
        assert!(log.current.is_none());
    }
}
