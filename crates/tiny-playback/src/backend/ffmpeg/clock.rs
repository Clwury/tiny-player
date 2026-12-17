use std::{
    collections::VecDeque,
    os::raw::c_int,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::thread;

use ffmpeg_sys_next as ffi;

use crate::render_host::{DecodedFrame, FramePts, VideoFrameTiming};

use super::{
    AUDIO_VIDEO_QUEUE_LIMIT_DURATION, AUDIO_VIDEO_QUEUE_TARGET_DURATION,
    DECODED_VIDEO_QUEUE_LIMIT_FRAMES, DECODED_VIDEO_QUEUE_TARGET_FRAMES,
    PGS_SUBTITLE_VIDEO_QUEUE_LIMIT_DURATION, PGS_SUBTITLE_VIDEO_QUEUE_TARGET_DURATION,
    VULKAN_AUDIO_VIDEO_QUEUE_LIMIT_DURATION, VULKAN_AUDIO_VIDEO_QUEUE_TARGET_DURATION,
    VULKAN_DECODED_VIDEO_QUEUE_LIMIT_FRAMES, VULKAN_DECODED_VIDEO_QUEUE_TARGET_FRAMES,
};
#[cfg(test)]
use super::{FfmpegControl, SCHEDULER_POLL_INTERVAL};

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WaitStatus {
    Ready,
    Interrupted,
}

pub(super) struct QueuedVideoFrame {
    pub(super) frame: DecodedFrame,
    pub(super) timeline_nsecs: u64,
    pub(super) duration_nsecs: u64,
    // The scheduler may extend `duration_nsecs` to hold the last good frame
    // across an accepted source/decode gap. Keep the duration that came from
    // the decoded frame separate so that a multi-second hold does not pretend
    // that the decoder has buffered multi-second future output.
    pub(super) source_duration_nsecs: u64,
}

impl QueuedVideoFrame {
    pub(super) fn presentation_timing(
        &self,
        now: Instant,
        played_nsecs: u64,
        rate: f64,
    ) -> Option<VideoFrameTiming> {
        if !rate.is_finite() || rate <= 0.0 || self.source_duration_nsecs == 0 {
            return None;
        }
        let wall = |ns: u64| Duration::try_from_secs_f64(ns as f64 / 1e9 / rate).ok();
        let offset = wall(self.timeline_nsecs.abs_diff(played_nsecs))?;
        let target = if self.timeline_nsecs >= played_nsecs {
            now.checked_add(offset)?
        } else {
            now.checked_sub(offset)?
        };
        let budget = wall(self.source_duration_nsecs)?;
        let end = target.checked_add(wall(self.duration_nsecs)?)?;
        (!budget.is_zero() && end > target).then_some(VideoFrameTiming {
            target,
            end,
            budget,
        })
    }

    pub(super) fn new(frame: DecodedFrame, timeline_nsecs: u64, duration_nsecs: u64) -> Self {
        Self {
            frame,
            timeline_nsecs,
            duration_nsecs,
            source_duration_nsecs: duration_nsecs,
        }
    }
}

pub(super) fn queued_video_coverage_duration(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
) -> Duration {
    queued_video_interval_coverage_duration(queued_video_frames, |frame| frame.duration_nsecs)
}

fn queued_video_source_coverage_duration(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
) -> Duration {
    queued_video_interval_coverage_duration(queued_video_frames, |frame| {
        frame.source_duration_nsecs
    })
}

fn queued_video_interval_coverage_duration(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    frame_duration_nsecs: impl Fn(&QueuedVideoFrame) -> u64,
) -> Duration {
    let Some(first) = queued_video_frames.front() else {
        return Duration::ZERO;
    };

    let mut coverage_nsecs = 0_u64;
    let mut run_start_nsecs = first.timeline_nsecs;
    let mut run_end_nsecs = first
        .timeline_nsecs
        .saturating_add(frame_duration_nsecs(first));
    for frame in queued_video_frames.iter().skip(1) {
        let frame_end_nsecs = frame
            .timeline_nsecs
            .saturating_add(frame_duration_nsecs(frame));
        if frame.timeline_nsecs > run_end_nsecs {
            coverage_nsecs =
                coverage_nsecs.saturating_add(run_end_nsecs.saturating_sub(run_start_nsecs));
            run_start_nsecs = frame.timeline_nsecs;
            run_end_nsecs = frame_end_nsecs;
        } else {
            run_end_nsecs = run_end_nsecs.max(frame_end_nsecs);
        }
    }
    coverage_nsecs = coverage_nsecs.saturating_add(run_end_nsecs.saturating_sub(run_start_nsecs));
    Duration::from_nanos(coverage_nsecs)
}

pub(super) fn queued_video_range_span(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
) -> Duration {
    match (queued_video_frames.front(), queued_video_frames.back()) {
        (Some(first), Some(last)) => Duration::from_nanos(
            last.timeline_nsecs
                .saturating_add(last.duration_nsecs)
                .saturating_sub(first.timeline_nsecs),
        ),
        _ => Duration::ZERO,
    }
}

pub(super) fn queued_video_duration(queued_video_frames: &VecDeque<QueuedVideoFrame>) -> Duration {
    queued_video_coverage_duration(queued_video_frames)
}

pub(super) fn queued_video_limit_duration(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    needs_subtitle_prefetch: bool,
) -> Duration {
    if queued_video_frames_have_vulkan(queued_video_frames) {
        VULKAN_AUDIO_VIDEO_QUEUE_LIMIT_DURATION
    } else if needs_subtitle_prefetch {
        PGS_SUBTITLE_VIDEO_QUEUE_LIMIT_DURATION
    } else {
        AUDIO_VIDEO_QUEUE_LIMIT_DURATION
    }
}

pub(super) fn queued_video_target_duration(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    needs_subtitle_prefetch: bool,
) -> Duration {
    if queued_video_frames_have_vulkan(queued_video_frames) {
        VULKAN_AUDIO_VIDEO_QUEUE_TARGET_DURATION
    } else if needs_subtitle_prefetch {
        PGS_SUBTITLE_VIDEO_QUEUE_TARGET_DURATION
    } else {
        AUDIO_VIDEO_QUEUE_TARGET_DURATION
    }
}

pub(super) fn queued_video_limit_frames(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    _needs_subtitle_prefetch: bool,
) -> usize {
    if queued_video_frames_have_vulkan(queued_video_frames) {
        return VULKAN_DECODED_VIDEO_QUEUE_LIMIT_FRAMES;
    }
    DECODED_VIDEO_QUEUE_LIMIT_FRAMES
}

pub(super) fn queued_video_target_frames(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    _needs_subtitle_prefetch: bool,
) -> usize {
    if queued_video_frames_have_vulkan(queued_video_frames) {
        return VULKAN_DECODED_VIDEO_QUEUE_TARGET_FRAMES;
    }
    DECODED_VIDEO_QUEUE_TARGET_FRAMES
}

pub(super) fn queued_video_limit_reached(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    needs_subtitle_prefetch: bool,
) -> bool {
    !queued_video_frames.is_empty()
        && (queued_video_source_coverage_duration(queued_video_frames)
            >= queued_video_limit_duration(queued_video_frames, needs_subtitle_prefetch)
            || queued_video_frames.len()
                >= queued_video_limit_frames(queued_video_frames, needs_subtitle_prefetch))
}

#[cfg(test)]
pub(super) fn queued_video_target_reached(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
    needs_subtitle_prefetch: bool,
) -> bool {
    !queued_video_frames.is_empty()
        && (queued_video_source_coverage_duration(queued_video_frames)
            >= queued_video_target_duration(queued_video_frames, needs_subtitle_prefetch)
            || queued_video_frames.len()
                >= queued_video_target_frames(queued_video_frames, needs_subtitle_prefetch))
}

pub(super) fn queued_video_frames_have_vulkan(
    queued_video_frames: &VecDeque<QueuedVideoFrame>,
) -> bool {
    queued_video_frames
        .iter()
        .any(|frame| frame.frame.pixels.uses_vulkan())
}

pub(super) fn frame_decode_error_flags(frame: *mut ffi::AVFrame) -> c_int {
    if frame.is_null() {
        return 0;
    }

    unsafe { (*frame).decode_error_flags }
}

pub(super) fn frame_is_corrupt(frame: *mut ffi::AVFrame) -> bool {
    if frame.is_null() {
        return false;
    }

    unsafe {
        ((*frame).flags & ffi::AV_FRAME_FLAG_CORRUPT) != 0 || (*frame).decode_error_flags != 0
    }
}

pub(super) struct PlaybackScheduler {
    start_instant: Instant,
    start_position_nsecs: u64,
    playback_rate: f64,
    paused_at: Option<Instant>,
}

impl PlaybackScheduler {
    pub(super) fn new(start_position_nsecs: u64) -> Self {
        Self {
            start_instant: Instant::now(),
            start_position_nsecs,
            playback_rate: 1.0,
            paused_at: None,
        }
    }

    pub(super) fn reset(&mut self, start_position_nsecs: u64) {
        self.reset_at(start_position_nsecs, Instant::now());
    }

    fn reset_at(&mut self, start_position_nsecs: u64, now: Instant) {
        self.start_instant = now;
        self.start_position_nsecs = start_position_nsecs;
        if self.paused_at.is_some() {
            self.paused_at = Some(now);
        }
    }

    pub(super) fn set_playback_rate(&mut self, rate: f64) {
        self.set_playback_rate_at(rate, Instant::now());
    }

    fn set_playback_rate_at(&mut self, rate: f64, now: Instant) {
        let rate = crate::rate::clamp_playback_rate(rate);
        if self.playback_rate == rate {
            return;
        }
        let position = self.current_timeline_at(now);
        self.reset_at(position, now);
        self.playback_rate = rate;
    }

    pub(super) fn set_paused(&mut self, paused: bool) {
        self.set_paused_at(paused, Instant::now());
    }

    fn set_paused_at(&mut self, paused: bool, now: Instant) {
        match (paused, self.paused_at) {
            (true, None) => self.paused_at = Some(now),
            (false, Some(paused_at)) => {
                self.start_instant = self
                    .start_instant
                    .checked_add(now.saturating_duration_since(paused_at))
                    .unwrap_or(self.start_instant);
                self.paused_at = None;
            }
            _ => {}
        }
    }

    pub(super) fn delay_by(&mut self, duration: Duration) {
        // A user pause freezes the entire coordinator interval, including
        // snapshot/command work between waits. Do not count its sleeps twice.
        if self.paused_at.is_some() {
            return;
        }
        self.start_instant = self
            .start_instant
            .checked_add(duration)
            .unwrap_or(self.start_instant);
    }

    pub(super) fn ready_for(&self, timeline_nsecs: u64) -> bool {
        if self.paused_at.is_some() {
            return false;
        }
        let target_offset = (timeline_nsecs.saturating_sub(self.start_position_nsecs) as f64
            / self.playback_rate) as u64;
        let target = self
            .start_instant
            .checked_add(Duration::from_nanos(target_offset))
            .unwrap_or(self.start_instant);
        Instant::now() >= target
    }

    pub(super) fn presentation_timing(&self, frame: &QueuedVideoFrame) -> Option<VideoFrameTiming> {
        let now = Instant::now();
        frame.presentation_timing(now, self.current_timeline_at(now), self.playback_rate)
    }

    pub(super) fn current_timeline_nsecs(&self) -> u64 {
        self.current_timeline_at(Instant::now())
    }

    fn current_timeline_at(&self, now: Instant) -> u64 {
        self.start_position_nsecs.saturating_add(
            (self
                .paused_at
                .unwrap_or(now)
                .saturating_duration_since(self.start_instant)
                .as_secs_f64()
                * self.playback_rate
                * 1_000_000_000.0) as u64,
        )
    }

    #[cfg(test)]
    pub(super) fn set_elapsed_for_test(&mut self, elapsed: Duration) {
        self.start_instant = Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(Instant::now);
    }

    #[cfg(test)]
    pub(super) fn wait_until(
        &mut self,
        timeline_nsecs: u64,
        control: &FfmpegControl,
    ) -> WaitStatus {
        let target_offset = (timeline_nsecs.saturating_sub(self.start_position_nsecs) as f64
            / self.playback_rate) as u64;
        loop {
            if control.should_interrupt() {
                return WaitStatus::Interrupted;
            }
            if control.is_paused() {
                let paused_at = Instant::now();
                if control.wait_while_paused() || control.has_pending_seek() {
                    return WaitStatus::Interrupted;
                }
                let paused_for = paused_at.elapsed();
                self.start_instant = self
                    .start_instant
                    .checked_add(paused_for)
                    .unwrap_or(self.start_instant);
                continue;
            }

            let target = self
                .start_instant
                .checked_add(Duration::from_nanos(target_offset))
                .unwrap_or(self.start_instant);
            let now = Instant::now();
            if now >= target {
                return WaitStatus::Ready;
            }
            thread::sleep((target - now).min(SCHEDULER_POLL_INTERVAL));
        }
    }
}

#[cfg(test)]
mod scheduler_pause_tests {
    use super::*;

    #[test]
    fn long_user_pause_excludes_coordinator_work_without_double_counting_waits() {
        for rate in [0.5, 1.0, 2.0] {
            let now = Instant::now();
            let position = 3_989_999_400_984;
            let mut scheduler = PlaybackScheduler::new(position);
            scheduler.reset_at(position, now);
            scheduler.set_playback_rate_at(rate, now);
            scheduler.set_paused_at(true, now);

            // The reported pause lasted 190.7 seconds. Accounting only for
            // blocking waits leaves coordinator work in the media timeline.
            scheduler.delay_by(Duration::from_secs(165));
            let resumed_at = now + Duration::from_millis(190_700);
            scheduler.set_paused_at(true, now + Duration::from_secs(100));
            assert_eq!(scheduler.current_timeline_at(resumed_at), position);
            assert!(!scheduler.ready_for(position));

            scheduler.set_paused_at(false, resumed_at);
            assert_eq!(scheduler.current_timeline_at(resumed_at), position);
            assert_eq!(
                scheduler.current_timeline_at(resumed_at + Duration::from_secs(1)),
                position + (rate * 1_000_000_000.0) as u64,
            );
        }
    }

    #[test]
    fn seek_and_rate_change_during_pause_preserve_the_new_frozen_position() {
        let now = Instant::now();
        let mut scheduler = PlaybackScheduler::new(0);
        scheduler.reset_at(0, now);
        scheduler.set_paused_at(true, now + Duration::from_secs(10));
        scheduler.reset_at(4_000_000_000_000, now + Duration::from_secs(60));
        scheduler.set_playback_rate_at(2.0, now + Duration::from_secs(90));
        scheduler.delay_by(Duration::from_secs(30));
        let resumed_at = now + Duration::from_secs(190);
        assert_eq!(scheduler.current_timeline_at(resumed_at), 4_000_000_000_000);
        scheduler.set_paused_at(false, resumed_at);
        assert_eq!(scheduler.current_timeline_at(resumed_at), 4_000_000_000_000);
        assert_eq!(
            scheduler.current_timeline_at(resumed_at + Duration::from_secs(1)),
            4_002_000_000_000,
        );
    }

    #[test]
    fn repeated_pauses_preserve_only_playing_time_and_rebuffer_delays() {
        let now = Instant::now();
        let mut scheduler = PlaybackScheduler::new(0);
        scheduler.reset_at(0, now);
        scheduler.set_paused_at(true, now + Duration::from_secs(2));
        scheduler.set_paused_at(false, now + Duration::from_secs(192));
        scheduler.set_paused_at(false, now + Duration::from_secs(193));
        scheduler.set_paused_at(true, now + Duration::from_secs(195));
        assert_eq!(
            scheduler.current_timeline_at(now + Duration::from_secs(200)),
            5_000_000_000
        );
        scheduler.set_paused_at(false, now + Duration::from_secs(255));
        scheduler.delay_by(Duration::from_secs(1));
        assert_eq!(
            scheduler.current_timeline_at(now + Duration::from_secs(259)),
            8_000_000_000
        );
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MappedTimestamp {
    pub(super) timeline_nsecs: u64,
    pub(super) sink_nsecs: u64,
}

#[derive(Clone)]
pub(super) struct TimestampMapper {
    start_nsecs: Option<u64>,
    fallback_first_nsecs: Option<u64>,
    start_position_nsecs: u64,
    fallback_step_nsecs: u64,
    last_timeline_nsecs: Option<u64>,
    last_contiguous_end_nsecs: Option<u64>,
}

impl TimestampMapper {
    pub(super) fn new(
        start_nsecs: Option<u64>,
        start_position_nsecs: u64,
        fallback_step_nsecs: Option<u64>,
    ) -> Self {
        Self {
            start_nsecs,
            fallback_first_nsecs: None,
            start_position_nsecs,
            fallback_step_nsecs: fallback_step_nsecs.unwrap_or(1),
            last_timeline_nsecs: None,
            last_contiguous_end_nsecs: None,
        }
    }

    pub(super) fn map(&mut self, timestamp: i64, time_base: ffi::AVRational) -> MappedTimestamp {
        self.map_with_monotonic_fallback(timestamp, time_base, true)
    }

    /// Read a packet PTS in the established playback timeline without learning
    /// an origin, advancing the decoded-frame clock, or synthesizing timestamps.
    pub(super) fn map_known_timestamp(
        &self,
        timestamp: i64,
        time_base: ffi::AVRational,
    ) -> Option<u64> {
        let nsecs = timestamp_to_nsecs(timestamp, time_base)?;
        if let Some(start_nsecs) = self.start_nsecs {
            Some(nsecs.saturating_sub(start_nsecs))
        } else {
            // Before the learned anchor the synthetic playback mapping is
            // ambiguous. Such packets cannot safely drive decoder dropping.
            let offset = nsecs.checked_sub(self.fallback_first_nsecs?)?;
            self.start_position_nsecs.checked_add(offset)
        }
    }

    /// Maps a timestamp from a verified decoder replay without carrying the
    /// pre-flush monotonic high-water forward. Decoder replay deliberately
    /// starts at an older safe anchor, so its original PTS must remain visible
    /// to the recovery trim instead of being synthesized into future frames.
    pub(super) fn map_authoritative(
        &mut self,
        timestamp: i64,
        time_base: ffi::AVRational,
    ) -> MappedTimestamp {
        self.map_with_monotonic_fallback(timestamp, time_base, false)
    }

    fn map_with_monotonic_fallback(
        &mut self,
        timestamp: i64,
        time_base: ffi::AVRational,
        enforce_monotonicity: bool,
    ) -> MappedTimestamp {
        // Zero is a valid PTS, including a seek landing at the stream origin.
        // Rebasing it to the target makes the monotonic fallback relabel all
        // following preroll frames as playable. Only missing/invalid PTS use
        // the synthetic seek-relative timeline.
        let mut timeline_nsecs = timestamp_to_nsecs(timestamp, time_base)
            .map(|nsecs| self.timeline_from_timestamp(nsecs))
            .unwrap_or_else(|| self.next_synthetic_timeline());

        if enforce_monotonicity
            && let Some(last_timeline_nsecs) = self.last_timeline_nsecs
            && timeline_nsecs <= last_timeline_nsecs
        {
            timeline_nsecs = last_timeline_nsecs.saturating_add(self.fallback_step_nsecs);
        }

        self.last_timeline_nsecs = Some(timeline_nsecs);
        MappedTimestamp {
            timeline_nsecs,
            sink_nsecs: timeline_nsecs.saturating_sub(self.start_position_nsecs),
        }
    }

    pub(super) fn map_contiguous(
        &mut self,
        timestamp: i64,
        time_base: ffi::AVRational,
        frame_duration_nsecs: u64,
        continuity_tolerance: Duration,
    ) -> MappedTimestamp {
        let previous_end_nsecs = self.last_contiguous_end_nsecs;
        let mut mapped = self.map(timestamp, time_base);
        if let Some(previous_end_nsecs) = previous_end_nsecs {
            let drift_nsecs = mapped.timeline_nsecs.abs_diff(previous_end_nsecs);
            if drift_nsecs <= duration_nsecs(continuity_tolerance) {
                mapped.timeline_nsecs = previous_end_nsecs;
                mapped.sink_nsecs = mapped
                    .timeline_nsecs
                    .saturating_sub(self.start_position_nsecs);
                self.last_timeline_nsecs = Some(mapped.timeline_nsecs);
            }
        }
        self.last_contiguous_end_nsecs =
            Some(mapped.timeline_nsecs.saturating_add(frame_duration_nsecs));
        mapped
    }

    pub(super) fn timeline_origin_nsecs(&self) -> Option<u64> {
        self.start_nsecs.or_else(|| {
            self.fallback_first_nsecs
                .map(|first| first.saturating_sub(self.start_position_nsecs))
        })
    }

    pub(super) fn last_contiguous_end_nsecs(&self) -> Option<u64> {
        self.last_contiguous_end_nsecs
    }

    fn timeline_from_timestamp(&mut self, nsecs: u64) -> u64 {
        if let Some(start_nsecs) = self.start_nsecs {
            nsecs.saturating_sub(start_nsecs)
        } else {
            let first_nsecs = *self.fallback_first_nsecs.get_or_insert(nsecs);
            self.start_position_nsecs
                .saturating_add(nsecs.saturating_sub(first_nsecs))
        }
    }

    fn next_synthetic_timeline(&self) -> u64 {
        self.last_timeline_nsecs
            .map(|last| last.saturating_add(self.fallback_step_nsecs))
            .unwrap_or(self.start_position_nsecs)
    }
}

pub(super) fn frame_best_effort_timestamp(frame: *mut ffi::AVFrame) -> i64 {
    unsafe {
        if (*frame).best_effort_timestamp != ffi::AV_NOPTS_VALUE {
            (*frame).best_effort_timestamp
        } else {
            (*frame).pts
        }
    }
}

pub(super) fn timestamp_to_nsecs(timestamp: i64, time_base: ffi::AVRational) -> Option<u64> {
    if timestamp == ffi::AV_NOPTS_VALUE || time_base.den <= 0 {
        return None;
    }
    let nsecs_time_base = ffi::AVRational {
        num: 1,
        den: 1_000_000_000,
    };
    let nsecs = unsafe { ffi::av_rescale_q(timestamp, time_base, nsecs_time_base) };
    u64::try_from(nsecs).ok()
}

pub(super) unsafe fn stream_frame_duration_nsecs(stream: *mut ffi::AVStream) -> Option<u64> {
    if stream.is_null() {
        return None;
    }

    unsafe {
        rational_frame_duration_nsecs((*stream).avg_frame_rate)
            .or_else(|| rational_frame_duration_nsecs((*stream).r_frame_rate))
    }
}

pub(super) fn rational_frame_duration_nsecs(rate: ffi::AVRational) -> Option<u64> {
    if rate.num <= 0 || rate.den <= 0 {
        return None;
    }

    Some(((rate.den as u64).saturating_mul(1_000_000_000) / rate.num as u64).max(1))
}

pub(super) fn seconds_to_nsecs(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }

    (seconds * 1_000_000_000.0).round().min(u64::MAX as f64) as u64
}

pub(super) fn nsecs_to_timestamp(nsecs: u64, time_base: ffi::AVRational) -> i64 {
    let nsecs_time_base = ffi::AVRational {
        num: 1,
        den: 1_000_000_000,
    };
    let nsecs = i64::try_from(nsecs).unwrap_or(i64::MAX);
    unsafe { ffi::av_rescale_q(nsecs, nsecs_time_base, time_base) }
}

pub(super) fn nsecs_to_seconds(nsecs: u64) -> f64 {
    nsecs as f64 / 1_000_000_000.0
}

pub(super) fn max_optional_seconds(current: Option<f64>, timeline_nsecs: u64) -> f64 {
    let next = nsecs_to_seconds(timeline_nsecs);
    current.map(|current| current.max(next)).unwrap_or(next)
}

pub(super) fn optional_buffered_value_changed(previous: Option<f64>, next: Option<f64>) -> bool {
    match (previous, next) {
        (None, None) => false,
        (Some(previous), Some(next)) => (previous - next).abs() >= 0.05,
        _ => true,
    }
}

pub(super) fn duration_nsecs(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

pub(super) fn pts_distance(left: FramePts, right: FramePts) -> u64 {
    left.nsecs.abs_diff(right.nsecs)
}
