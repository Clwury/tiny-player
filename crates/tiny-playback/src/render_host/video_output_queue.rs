use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use super::{DecodedFrame, FrameBufferPool, PlaybackSessionId, RenderSize, VulkanDecodeDevice};

#[derive(Clone, Default)]
pub struct VideoOutputQueue {
    inner: Arc<Mutex<VideoOutputQueueState>>,
    #[cfg(target_os = "linux")]
    pub(crate) upload_link: crate::libplacebo::mapped_upload::UploadLink,
}

/// Wall-clock presentation interval and nominal render budget. An extended
/// hold across a gap changes the former, never the latter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VideoFrameTiming {
    pub target: Instant,
    pub end: Instant,
    pub budget: Duration,
}

struct QueuedOutput {
    frame: DecodedFrame,
    timing: Option<VideoFrameTiming>,
}

pub(crate) const VIDEO_MINIMUM_PRESENT_INTERVAL: Duration = Duration::from_millis(100);
const VIDEO_OUTPUT_QUEUE_CAPACITY: usize = 3;
const VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER: Duration = Duration::from_millis(3);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoOutputQueueSnapshot {
    pub active_session_id: PlaybackSessionId,
    pub queued_frames: usize,
    pub queue_capacity: usize,
    pub dropped_frames: u64,
    pub render_backpressure: RenderBackpressure,
    pub last_presentation: Option<VideoPresentation>,
}

/// A rendered frame handed to the UI for display, scoped to the current VO
/// presentation generation. This is feedback, not the decoder's forward PTS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoPresentation {
    pub sequence: u64,
    pub timeline_nsecs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VulkanPrewarmTicket {
    session_id: PlaybackSessionId,
    presentation_generation: u64,
    request_id: u64,
    device_key: usize,
}

impl VulkanPrewarmTicket {
    pub fn session_id(self) -> PlaybackSessionId {
        self.session_id
    }

    pub fn device_key(self) -> usize {
        self.device_key
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VulkanPrewarmStatus {
    Pending,
    Ready,
    Failed(String),
    Stale,
}

impl VideoOutputQueueSnapshot {
    pub fn render_backlogged(self) -> bool {
        self.queued_frames > 0 && self.render_backpressure.is_backlogged()
    }

    pub fn blocked_on(self) -> Option<&'static str> {
        if self.render_backlogged() {
            Some("render_worker")
        } else if self.queued_frames >= self.queue_capacity {
            Some("vo_queue")
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum VideoOutputQueuePushPolicy {
    DropOldest,
    DropBackloggedNonKey,
    ReplacePending,
    WouldBlock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoOutputQueuePushResult {
    Queued,
    DroppedOldest,
    DroppedBacklogged,
    ReplacedPending,
    WouldBlock,
    InactiveSession,
}

impl VideoOutputQueuePushResult {
    pub fn accepted(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::DroppedOldest | Self::ReplacedPending
        )
    }

    pub fn dropped_oldest(self) -> bool {
        matches!(self, Self::DroppedOldest)
    }

    pub fn dropped_backlogged(self) -> bool {
        matches!(self, Self::DroppedBacklogged)
    }

    #[allow(dead_code)]
    pub fn replaced_pending(self) -> bool {
        matches!(self, Self::ReplacedPending)
    }

    #[allow(dead_code)]
    pub fn would_block(self) -> bool {
        matches!(self, Self::WouldBlock)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoOutputQueueAdmission {
    pub before: VideoOutputQueueSnapshot,
    pub after: VideoOutputQueueSnapshot,
    pub result: VideoOutputQueuePushResult,
    pub replaced_pending_frame: bool,
}

impl VideoOutputQueueAdmission {
    pub fn accepted(self) -> bool {
        self.result.accepted()
    }

    pub fn dropped_backlogged(self) -> bool {
        self.result.dropped_backlogged()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderBackpressure {
    pub rendering: bool,
    pub pending_requests: usize,
    pub last_render_nsecs: u64,
    pub average_render_nsecs: u64,
}

impl RenderBackpressure {
    const SLOW_AVERAGE_NS: u64 = 33_000_000;
    const SLOW_FRAME_NS: u64 = 50_000_000;

    fn should_drop_non_key_frame(self, queued: usize) -> bool {
        // A resize can make the last render slow without delaying the next
        // one. Keep flow control active, but don't drop while only a single
        // frame is waiting. Sustained overload can still shed work before
        // the bounded queue fills.
        if !self.rendering || queued == 0 {
            return false;
        }
        if self.pending_requests > 0 {
            return self.render_is_slow();
        }
        queued > 1 && self.average_render_nsecs >= Self::SLOW_AVERAGE_NS
    }

    pub fn is_backlogged(self) -> bool {
        self.rendering && (self.pending_requests > 0 || self.render_is_slow())
    }

    fn render_is_slow(self) -> bool {
        self.average_render_nsecs >= Self::SLOW_AVERAGE_NS
            || self.last_render_nsecs >= Self::SLOW_FRAME_NS
    }
}

#[derive(Default)]
struct VideoOutputQueueState {
    presenter_wakeup: Option<Weak<dyn Fn() + Send + Sync>>,
    active_session_id: PlaybackSessionId,
    presentation_generation: u64,
    frames: VecDeque<QueuedOutput>,
    current_size: Option<RenderSize>,
    pending_size_change: Option<RenderSize>,
    vulkan_prewarm: Option<VulkanPrewarmState>,
    next_vulkan_prewarm_request_id: u64,
    buffer_pool: FrameBufferPool,
    render_backpressure: RenderBackpressure,
    dropped_frames: u64,
    presentation_sequence: u64,
    #[cfg(target_os = "linux")]
    first_render_requested: bool,
    last_presented_at: Option<Instant>,
    select_by_deadline: bool,
    last_presentation: Option<VideoPresentation>,
    auto_hardware_fallback: bool,
    hardware_render_error: Option<String>,
}

struct VulkanPrewarmState {
    ticket: VulkanPrewarmTicket,
    pending_device: Option<Arc<VulkanDecodeDevice>>,
    result: Option<std::result::Result<(), String>>,
}

impl VideoOutputQueue {
    pub(crate) fn set_presenter_wakeup(&self, wakeup: Weak<dyn Fn() + Send + Sync>) {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        state.presenter_wakeup = Some(wakeup);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn waiting_for_first_presentation(
        &self,
        session_id: PlaybackSessionId,
        elapsed: Duration,
    ) -> bool {
        // A registered wakeup may belong to a hidden view. Only extend the
        // grace period once this generation actually handed a frame to the
        // renderer. Its first pipeline creation can outlast the normal wait.
        const PRESENTER_GRACE: Duration = Duration::from_millis(450);
        const RENDER_GRACE: Duration = Duration::from_secs(1);
        if elapsed >= RENDER_GRACE {
            return false;
        }
        let state = self.inner.lock().expect("video output queue poisoned");
        (elapsed < PRESENTER_GRACE || state.first_render_requested)
            && state.active_session_id == session_id
            && state.presentation_sequence == 0
            && state
                .presenter_wakeup
                .as_ref()
                .is_some_and(|w| w.strong_count() > 0)
    }

    pub(crate) fn wake_presenter(&self) {
        let wakeup = self
            .inner
            .lock()
            .expect("video output queue poisoned")
            .presenter_wakeup
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(wakeup) = wakeup {
            wakeup();
        }
    }

    pub fn buffer_pool(&self) -> FrameBufferPool {
        self.inner
            .lock()
            .expect("video output queue poisoned")
            .buffer_pool
            .clone()
    }

    pub fn begin_session(&self, session_id: PlaybackSessionId) {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        let buffer_pool = state.buffer_pool.clone();
        let render_backpressure = state.render_backpressure;
        let presenter_wakeup = state.presenter_wakeup.take();
        let presentation_generation = state.presentation_generation.wrapping_add(1);
        let retired = std::mem::replace(
            &mut *state,
            VideoOutputQueueState {
                presenter_wakeup,
                active_session_id: session_id,
                presentation_generation,
                frames: VecDeque::new(),
                current_size: None,
                pending_size_change: None,
                vulkan_prewarm: None,
                next_vulkan_prewarm_request_id: 0,
                buffer_pool,
                render_backpressure,
                dropped_frames: 0,
                presentation_sequence: 0,
                #[cfg(target_os = "linux")]
                first_render_requested: false,
                last_presented_at: None,
                select_by_deadline: false,
                last_presentation: None,
                auto_hardware_fallback: false,
                hardware_render_error: None,
            },
        );
        drop(state);
        drop(retired);
    }

    /// Drops frames waiting to be rendered while leaving the renderer's currently
    /// visible image untouched.
    pub fn discard_pending_frames(&self, session_id: PlaybackSessionId) -> usize {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        if state.active_session_id != session_id {
            return 0;
        }
        let discarded = std::mem::take(&mut state.frames);
        let prewarm = state.vulkan_prewarm.take();
        state.pending_size_change = None;
        state.hardware_render_error = None;
        state.presentation_generation = state.presentation_generation.wrapping_add(1);
        state.last_presentation = None;
        #[cfg(target_os = "linux")]
        {
            state.first_render_requested = false;
        }
        state.last_presented_at = None;
        state.select_by_deadline = false;
        drop(state);
        drop(prewarm);
        discarded.len()
    }

    pub fn presentation_identity(&self) -> (PlaybackSessionId, u64) {
        let state = self.inner.lock().expect("video output queue poisoned");
        (state.active_session_id, state.presentation_generation)
    }

    pub fn record_presentation(
        &self,
        identity: (PlaybackSessionId, u64),
        timeline_nsecs: u64,
    ) -> bool {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        if (state.active_session_id, state.presentation_generation) != identity {
            return false;
        }
        state.presentation_sequence = state.presentation_sequence.wrapping_add(1);
        state.last_presented_at = Some(Instant::now());
        state.last_presentation = Some(VideoPresentation {
            sequence: state.presentation_sequence,
            timeline_nsecs,
        });
        true
    }

    #[allow(dead_code)]
    pub fn push(&self, session_id: PlaybackSessionId, frame: DecodedFrame) -> bool {
        self.push_with_result(session_id, frame).accepted()
    }

    pub fn push_with_result(
        &self,
        session_id: PlaybackSessionId,
        frame: DecodedFrame,
    ) -> VideoOutputQueuePushResult {
        self.push_with_policy(session_id, frame, VideoOutputQueuePushPolicy::DropOldest)
    }

    pub(crate) fn admit_frame(
        &self,
        session_id: PlaybackSessionId,
        frame: DecodedFrame,
        timing: Option<VideoFrameTiming>,
    ) -> VideoOutputQueueAdmission {
        let started_at = Instant::now();
        let before_started_at = Instant::now();
        let before = self.snapshot();
        let before_snapshot = before_started_at.elapsed();
        let push_started_at = Instant::now();
        let result = self.push_queued(
            session_id,
            frame,
            timing,
            VideoOutputQueuePushPolicy::DropBackloggedNonKey,
        );
        let push = push_started_at.elapsed();
        let after_started_at = Instant::now();
        let after = self.snapshot();
        let after_snapshot = after_started_at.elapsed();
        let admission = VideoOutputQueueAdmission {
            before,
            after,
            result,
            replaced_pending_frame: before.queued_frames > 0,
        };
        log_video_output_queue_admit_timing(VideoOutputQueueAdmitTiming {
            session_id,
            total: started_at.elapsed(),
            before_snapshot,
            push,
            after_snapshot,
            admission,
        });
        admission
    }

    pub fn push_with_policy(
        &self,
        session_id: PlaybackSessionId,
        frame: DecodedFrame,
        policy: VideoOutputQueuePushPolicy,
    ) -> VideoOutputQueuePushResult {
        self.push_queued(session_id, frame, None, policy)
    }

    fn push_queued(
        &self,
        session_id: PlaybackSessionId,
        frame: DecodedFrame,
        timing: Option<VideoFrameTiming>,
        policy: VideoOutputQueuePushPolicy,
    ) -> VideoOutputQueuePushResult {
        let started_at = Instant::now();
        let lock_started_at = Instant::now();
        let mut state = self.inner.lock().expect("video output queue poisoned");
        let lock_wait = lock_started_at.elapsed();
        if state.active_session_id != session_id {
            let active_session_id = state.active_session_id;
            let queued_frames = state.frames.len();
            let dropped_frames = state.dropped_frames;
            drop(state);
            log_video_output_queue_push_timing(VideoOutputQueuePushTiming {
                session_id,
                active_session_id,
                policy,
                result: VideoOutputQueuePushResult::InactiveSession,
                total: started_at.elapsed(),
                lock_wait,
                queued_frames,
                dropped_frames,
            });
            return VideoOutputQueuePushResult::InactiveSession;
        }
        // An outstanding import and one waiting frame are common at startup.
        // Keep an on-time successor. During deadline selection the consumer
        // can also choose between several queued frames at submission.
        let on_time = (state.select_by_deadline || state.frames.len() == 1)
            && timing.is_some_and(|t| t.end > started_at);
        if matches!(policy, VideoOutputQueuePushPolicy::DropBackloggedNonKey)
            && !on_time
            && !frame.key_frame
            && state
                .render_backpressure
                .should_drop_non_key_frame(state.frames.len())
        {
            state.dropped_frames = state.dropped_frames.saturating_add(1);
            let active_session_id = state.active_session_id;
            let queued_frames = state.frames.len();
            let dropped_frames = state.dropped_frames;
            drop(state);
            log_video_output_queue_push_timing(VideoOutputQueuePushTiming {
                session_id,
                active_session_id,
                policy,
                result: VideoOutputQueuePushResult::DroppedBacklogged,
                total: started_at.elapsed(),
                lock_wait,
                queued_frames,
                dropped_frames,
            });
            return VideoOutputQueuePushResult::DroppedBacklogged;
        }
        if state.current_size != Some(frame.size) {
            state.current_size = Some(frame.size);
            state.pending_size_change = Some(frame.size);
        }
        let mut evicted = None;
        let mut result = VideoOutputQueuePushResult::Queued;
        if state.frames.len() >= VIDEO_OUTPUT_QUEUE_CAPACITY {
            match policy {
                VideoOutputQueuePushPolicy::DropOldest
                | VideoOutputQueuePushPolicy::DropBackloggedNonKey => {
                    evicted = state.frames.pop_front();
                    state.dropped_frames = state.dropped_frames.saturating_add(1);
                    result = VideoOutputQueuePushResult::DroppedOldest;
                }
                VideoOutputQueuePushPolicy::ReplacePending => {
                    evicted = state.frames.pop_back();
                    state.dropped_frames = state.dropped_frames.saturating_add(1);
                    result = VideoOutputQueuePushResult::ReplacedPending;
                }
                VideoOutputQueuePushPolicy::WouldBlock => {
                    let active_session_id = state.active_session_id;
                    let queued_frames = state.frames.len();
                    let dropped_frames = state.dropped_frames;
                    drop(state);
                    log_video_output_queue_push_timing(VideoOutputQueuePushTiming {
                        session_id,
                        active_session_id,
                        policy,
                        result: VideoOutputQueuePushResult::WouldBlock,
                        total: started_at.elapsed(),
                        lock_wait,
                        queued_frames,
                        dropped_frames,
                    });
                    return VideoOutputQueuePushResult::WouldBlock;
                }
            }
        }
        state.frames.push_back(QueuedOutput { frame, timing });
        let wakeup = state.presenter_wakeup.as_ref().and_then(Weak::upgrade);
        let active_session_id = state.active_session_id;
        let queued_frames = state.frames.len();
        let dropped_frames = state.dropped_frames;
        drop(state);
        if let Some(wakeup) = wakeup {
            wakeup();
        }
        // Returning VA surfaces or Vulkan images may enter driver locks.
        drop(evicted);
        log_video_output_queue_push_timing(VideoOutputQueuePushTiming {
            session_id,
            active_session_id,
            policy,
            result,
            total: started_at.elapsed(),
            lock_wait,
            queued_frames,
            dropped_frames,
        });
        result
    }

    #[allow(dead_code)]
    pub fn take_frame(&self) -> Option<DecodedFrame> {
        self.take_next_frame()
    }

    pub fn take_next_frame(&self) -> Option<DecodedFrame> {
        self.inner
            .lock()
            .expect("video output queue poisoned")
            .frames
            .pop_front()
            .map(|entry| entry.frame)
    }

    /// Only skip work once a render slot is available. Never wait for a
    /// future frame, nor discard the only frame able to refresh the screen.
    pub(crate) fn take_for_render(
        &self,
        now: Instant,
        realtime: bool,
        retired: &mut Vec<DecodedFrame>,
    ) -> Option<(DecodedFrame, Option<VideoFrameTiming>, u64)> {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        state.select_by_deadline = realtime;
        let mut current = state.frames.pop_front()?;
        #[cfg(target_os = "linux")]
        if state.presentation_sequence == 0 {
            state.first_render_requested = true;
        }
        if realtime
            && state.last_presented_at.is_some_and(|last| {
                now.saturating_duration_since(last) < VIDEO_MINIMUM_PRESENT_INTERVAL
            })
        {
            while !current.frame.key_frame
                && let Some(timing) = current.timing
                && now >= timing.end
                && let Some(next) = state.frames.front()
                && next.frame.size == current.frame.size
                && let Some(newer) = next.timing
                && newer.target > timing.target
                && newer.target <= now
            {
                retired.push(current.frame);
                state.dropped_frames = state.dropped_frames.saturating_add(1);
                current = state.frames.pop_front().unwrap();
            }
        }
        Some((current.frame, current.timing, state.dropped_frames))
    }

    pub fn snapshot(&self) -> VideoOutputQueueSnapshot {
        let started_at = Instant::now();
        let lock_started_at = Instant::now();
        let state = self.inner.lock().expect("video output queue poisoned");
        let lock_wait = lock_started_at.elapsed();
        let snapshot = VideoOutputQueueSnapshot {
            active_session_id: state.active_session_id,
            queued_frames: state.frames.len(),
            queue_capacity: VIDEO_OUTPUT_QUEUE_CAPACITY,
            dropped_frames: state.dropped_frames,
            render_backpressure: state.render_backpressure,
            last_presentation: state.last_presentation,
        };
        drop(state);
        log_video_output_queue_snapshot_timing(started_at.elapsed(), lock_wait, snapshot);
        snapshot
    }

    pub fn take_size_change(&self) -> Option<(PlaybackSessionId, RenderSize)> {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        let size = state.pending_size_change.take()?;
        Some((state.active_session_id, size))
    }

    pub fn request_vulkan_prewarm(
        &self,
        session_id: PlaybackSessionId,
        device: Arc<VulkanDecodeDevice>,
    ) -> Option<VulkanPrewarmTicket> {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        if state.active_session_id != session_id {
            return None;
        }
        state.next_vulkan_prewarm_request_id = state.next_vulkan_prewarm_request_id.wrapping_add(1);
        let ticket = VulkanPrewarmTicket {
            session_id,
            presentation_generation: state.presentation_generation,
            request_id: state.next_vulkan_prewarm_request_id,
            device_key: device.key(),
        };
        state.vulkan_prewarm = Some(VulkanPrewarmState {
            ticket,
            pending_device: Some(device),
            result: None,
        });
        drop(state);
        self.wake_presenter();
        Some(ticket)
    }

    pub fn take_vulkan_prewarm(&self) -> Option<(VulkanPrewarmTicket, Arc<VulkanDecodeDevice>)> {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        let prewarm = state.vulkan_prewarm.as_mut()?;
        let device = prewarm.pending_device.take()?;
        Some((prewarm.ticket, device))
    }

    pub fn complete_vulkan_prewarm(
        &self,
        ticket: VulkanPrewarmTicket,
        result: std::result::Result<(), String>,
    ) -> bool {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        let active_identity_matches = state.active_session_id == ticket.session_id
            && state.presentation_generation == ticket.presentation_generation;
        let Some(prewarm) = state.vulkan_prewarm.as_mut() else {
            return false;
        };
        if !active_identity_matches || prewarm.ticket != ticket {
            return false;
        }
        prewarm.result = Some(result.clone());
        if state.auto_hardware_fallback
            && let Err(error) = result
        {
            state.hardware_render_error = Some(format!("Vulkan renderer prewarm failed: {error}"));
        }
        true
    }

    pub(crate) fn set_auto_hardware_fallback(&self, session: PlaybackSessionId, enabled: bool) {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        if state.active_session_id == session {
            state.auto_hardware_fallback = enabled;
            state.hardware_render_error = None;
        }
    }

    pub(crate) fn report_hardware_render_error(
        &self,
        identity: (PlaybackSessionId, u64),
        error: String,
    ) -> bool {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        if state.active_session_id != identity.0 || state.presentation_generation != identity.1 {
            // An old render may finish after a seek or backend replacement.
            return true;
        }
        if !state.auto_hardware_fallback {
            return false;
        }
        state.hardware_render_error.get_or_insert(error);
        true
    }

    pub(crate) fn take_hardware_render_error(&self, session: PlaybackSessionId) -> Option<String> {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        (state.active_session_id == session)
            .then(|| state.hardware_render_error.take())
            .flatten()
    }

    pub fn vulkan_prewarm_status(&self, ticket: VulkanPrewarmTicket) -> VulkanPrewarmStatus {
        let state = self.inner.lock().expect("video output queue poisoned");
        if state.active_session_id != ticket.session_id
            || state.presentation_generation != ticket.presentation_generation
        {
            return VulkanPrewarmStatus::Stale;
        }
        let Some(prewarm) = state.vulkan_prewarm.as_ref() else {
            return VulkanPrewarmStatus::Stale;
        };
        if prewarm.ticket != ticket {
            return VulkanPrewarmStatus::Stale;
        }
        match prewarm.result.as_ref() {
            None => VulkanPrewarmStatus::Pending,
            Some(Ok(())) => VulkanPrewarmStatus::Ready,
            Some(Err(error)) => VulkanPrewarmStatus::Failed(error.clone()),
        }
    }

    pub fn update_render_backpressure(&self, backpressure: RenderBackpressure) {
        self.inner
            .lock()
            .expect("video output queue poisoned")
            .render_backpressure = backpressure;
    }

    pub fn clear(&self) {
        let mut state = self.inner.lock().expect("video output queue poisoned");
        let buffer_pool = state.buffer_pool.clone();
        *state = VideoOutputQueueState {
            presenter_wakeup: state.presenter_wakeup.take(),
            buffer_pool,
            ..VideoOutputQueueState::default()
        };
    }
}

#[derive(Clone, Copy)]
struct VideoOutputQueueAdmitTiming {
    session_id: PlaybackSessionId,
    total: Duration,
    before_snapshot: Duration,
    push: Duration,
    after_snapshot: Duration,
    admission: VideoOutputQueueAdmission,
}

#[derive(Clone, Copy)]
struct VideoOutputQueuePushTiming {
    session_id: PlaybackSessionId,
    active_session_id: PlaybackSessionId,
    policy: VideoOutputQueuePushPolicy,
    result: VideoOutputQueuePushResult,
    total: Duration,
    lock_wait: Duration,
    queued_frames: usize,
    dropped_frames: u64,
}

fn log_video_output_queue_admit_timing(timing: VideoOutputQueueAdmitTiming) {
    tracing::trace!(
        session_id = ?timing.session_id,
        total_ms = timing.total.as_secs_f64() * 1000.0,
        before_snapshot_ms = timing.before_snapshot.as_secs_f64() * 1000.0,
        push_ms = timing.push.as_secs_f64() * 1000.0,
        after_snapshot_ms = timing.after_snapshot.as_secs_f64() * 1000.0,
        result = ?timing.admission.result,
        before_queued_frames = timing.admission.before.queued_frames,
        after_queued_frames = timing.admission.after.queued_frames,
        dropped_frames = timing.admission.after.dropped_frames,
        render_backlogged = timing.admission.before.render_backlogged(),
        "VO queue admission timing"
    );
    if timing.total < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
        && timing.before_snapshot < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
        && timing.push < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
        && timing.after_snapshot < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
    {
        return;
    }
    tracing::debug!(
        session_id = ?timing.session_id,
        total_ms = timing.total.as_secs_f64() * 1000.0,
        before_snapshot_ms = timing.before_snapshot.as_secs_f64() * 1000.0,
        push_ms = timing.push.as_secs_f64() * 1000.0,
        after_snapshot_ms = timing.after_snapshot.as_secs_f64() * 1000.0,
        result = ?timing.admission.result,
        before_queued_frames = timing.admission.before.queued_frames,
        after_queued_frames = timing.admission.after.queued_frames,
        dropped_frames = timing.admission.after.dropped_frames,
        render_backlogged = timing.admission.before.render_backlogged(),
        "VO queue admission completed slowly"
    );
}

fn log_video_output_queue_push_timing(timing: VideoOutputQueuePushTiming) {
    tracing::trace!(
        session_id = ?timing.session_id,
        active_session_id = ?timing.active_session_id,
        policy = ?timing.policy,
        result = ?timing.result,
        total_ms = timing.total.as_secs_f64() * 1000.0,
        lock_wait_ms = timing.lock_wait.as_secs_f64() * 1000.0,
        queued_frames = timing.queued_frames,
        dropped_frames = timing.dropped_frames,
        "VO queue push timing"
    );
    if timing.total < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
        && timing.lock_wait < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
    {
        return;
    }
    tracing::debug!(
        session_id = ?timing.session_id,
        active_session_id = ?timing.active_session_id,
        policy = ?timing.policy,
        result = ?timing.result,
        total_ms = timing.total.as_secs_f64() * 1000.0,
        lock_wait_ms = timing.lock_wait.as_secs_f64() * 1000.0,
        queued_frames = timing.queued_frames,
        dropped_frames = timing.dropped_frames,
        "VO queue push completed slowly"
    );
}

fn log_video_output_queue_snapshot_timing(
    total: Duration,
    lock_wait: Duration,
    snapshot: VideoOutputQueueSnapshot,
) {
    tracing::trace!(
        active_session_id = ?snapshot.active_session_id,
        total_ms = total.as_secs_f64() * 1000.0,
        lock_wait_ms = lock_wait.as_secs_f64() * 1000.0,
        queued_frames = snapshot.queued_frames,
        queue_capacity = snapshot.queue_capacity,
        dropped_frames = snapshot.dropped_frames,
        render_backlogged = snapshot.render_backlogged(),
        pending_render_requests = snapshot.render_backpressure.pending_requests,
        render_last_ms = snapshot.render_backpressure.last_render_nsecs as f64 / 1_000_000.0,
        render_avg_ms = snapshot.render_backpressure.average_render_nsecs as f64 / 1_000_000.0,
        "VO queue snapshot timing"
    );
    if total < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
        && lock_wait < VIDEO_OUTPUT_QUEUE_TIMING_LOG_AFTER
    {
        return;
    }
    tracing::debug!(
        active_session_id = ?snapshot.active_session_id,
        total_ms = total.as_secs_f64() * 1000.0,
        lock_wait_ms = lock_wait.as_secs_f64() * 1000.0,
        queued_frames = snapshot.queued_frames,
        queue_capacity = snapshot.queue_capacity,
        dropped_frames = snapshot.dropped_frames,
        render_backlogged = snapshot.render_backlogged(),
        pending_render_requests = snapshot.render_backpressure.pending_requests,
        render_last_ms = snapshot.render_backpressure.last_render_nsecs as f64 / 1_000_000.0,
        render_avg_ms = snapshot.render_backpressure.average_render_nsecs as f64 / 1_000_000.0,
        "VO queue snapshot completed slowly"
    );
}

#[cfg(test)]
mod tests {
    use super::{
        RenderBackpressure, VideoFrameTiming, VideoOutputQueue, VideoOutputQueuePushPolicy,
        VideoOutputQueuePushResult, VulkanPrewarmStatus,
    };
    use crate::render_host::{
        DecodedFrame, FfmpegAvBufferRef, FramePixels, PlaybackSessionId, RenderSize,
        VulkanDecodeDevice, VulkanDecodeQueue, VulkanDecodeQueues,
    };
    use std::{
        ptr,
        time::{Duration, Instant},
    };

    fn queue_timed_frame(queue: &VideoOutputQueue, target: Option<Instant>, key_frame: bool) {
        let timing = target.map(|target| VideoFrameTiming {
            target,
            end: target + Duration::from_millis(40),
            budget: Duration::from_millis(40),
        });
        let frame = DecodedFrame {
            size: RenderSize {
                width: 1,
                height: 1,
            },
            pts: None,
            key_frame,
            pixels: FramePixels::Bgra8(vec![0; 4].into()),
        };
        assert!(
            queue
                .admit_frame(PlaybackSessionId::default(), frame, timing)
                .accepted()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_render_request_in_the_current_generation_extends_the_first_frame_wait() {
        use std::sync::Arc;
        let queue = VideoOutputQueue::default();
        let session = PlaybackSessionId::default();
        let waiting = |ms| queue.waiting_for_first_presentation(session, Duration::from_millis(ms));
        assert!(!waiting(0));
        let wakeup: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        queue.set_presenter_wakeup(Arc::downgrade(&wakeup));
        assert!(waiting(449));
        assert!(
            queue
                .take_for_render(Instant::now(), false, &mut Vec::new())
                .is_none()
        );
        queue_timed_frame(&queue, None, true);
        assert!(!waiting(450));
        let take = || {
            queue
                .take_for_render(Instant::now(), false, &mut Vec::new())
                .unwrap()
        };
        take();
        assert!(waiting(450));
        assert!(waiting(999));
        assert!(!waiting(1000));
        assert!(!queue.waiting_for_first_presentation(PlaybackSessionId(42), Duration::ZERO));
        let stale = queue.presentation_identity();
        queue.discard_pending_frames(session);
        assert!(!waiting(450));
        queue_timed_frame(&queue, None, true);
        take();
        queue.record_presentation(stale, 1);
        assert!(waiting(600));
        queue.record_presentation(queue.presentation_identity(), 1);
        assert!(!waiting(0));
        queue.begin_session(session);
        assert!(!waiting(450));
        queue_timed_frame(&queue, None, true);
        take();
        drop(wakeup);
        assert!(!waiting(600));
    }

    #[test]
    fn a_pending_import_does_not_shed_an_on_time_frame_behind_one_waiter() {
        let queue = VideoOutputQueue::default();
        queue.update_render_backpressure(RenderBackpressure {
            rendering: true,
            pending_requests: 1,
            last_render_nsecs: 130_000_000,
            ..Default::default()
        });
        let now = Instant::now();
        queue_timed_frame(&queue, None, false);
        queue_timed_frame(&queue, Some(now + Duration::from_millis(10)), false);
        assert_eq!(queue.snapshot().queued_frames, 2);
        assert_eq!(queue.snapshot().dropped_frames, 0);
    }

    #[test]
    fn deadline_selection_accepts_a_due_successor_despite_previous_slow_render() {
        let queue = VideoOutputQueue::default();
        let mut retired = Vec::new();
        let now = Instant::now();
        assert!(queue.take_for_render(now, true, &mut retired).is_none());
        assert!(queue.record_presentation(queue.presentation_identity(), 0));
        queue.update_render_backpressure(RenderBackpressure {
            rendering: true,
            pending_requests: 1,
            last_render_nsecs: 55_000_000,
            ..Default::default()
        });
        queue_timed_frame(&queue, Some(now - Duration::from_millis(60)), false);
        queue_timed_frame(&queue, Some(now + Duration::from_millis(5)), false);
        let next = now + Duration::from_millis(45);
        queue_timed_frame(&queue, Some(next), false);
        assert_eq!(queue.snapshot().dropped_frames, 0);
        let (_, timing, drops) = queue.take_for_render(next, true, &mut retired).unwrap();
        assert_eq!(timing.unwrap().target, next);
        assert_eq!(drops, 2);
        assert_eq!(retired.len(), 2);
    }

    #[test]
    fn renderer_skips_only_superseded_expired_frames_and_counts_each_once() {
        let queue = VideoOutputQueue::default();
        assert!(queue.record_presentation(queue.presentation_identity(), 0));
        let now = Instant::now();
        for age in [120, 80, 40] {
            queue_timed_frame(&queue, Some(now - Duration::from_millis(age)), false);
        }
        let mut retired = Vec::new();
        let (_, timing, dropped) = queue.take_for_render(now, true, &mut retired).unwrap();
        assert_eq!(timing.unwrap().end, now);
        assert_eq!(retired.len(), 2);
        assert_eq!(dropped, 2);
        assert_eq!(queue.snapshot().dropped_frames, 2);
        assert_eq!(queue.snapshot().queued_frames, 0);
    }

    #[test]
    fn renderer_preserves_first_paused_key_forced_and_starved_frames() {
        for reason in [
            "first", "seek", "paused", "key", "forced", "starved", "future", "valid", "untimed",
        ] {
            let queue = VideoOutputQueue::default();
            if reason != "first" {
                assert!(queue.record_presentation(queue.presentation_identity(), 0));
            }
            if reason == "seek" {
                queue.discard_pending_frames(PlaybackSessionId::default());
            }
            let now =
                Instant::now() + Duration::from_millis(if reason == "starved" { 100 } else { 0 });
            let age = if reason == "valid" { 35 } else { 80 };
            let first = (reason != "forced").then_some(now - Duration::from_millis(age));
            let next = (reason != "untimed").then_some(if reason == "future" {
                now + Duration::from_millis(1)
            } else {
                now
            });
            queue_timed_frame(&queue, first, reason == "key");
            queue_timed_frame(&queue, next, false);
            let mut retired = Vec::new();
            let (_, timing, dropped) = queue
                .take_for_render(now, reason != "paused", &mut retired)
                .unwrap();
            assert_eq!(timing.map(|t| t.target), first, "{reason}");
            assert_eq!(dropped, 0, "{reason}");
            assert!(retired.is_empty());
            assert_eq!(queue.snapshot().queued_frames, 1);
        }
    }

    #[test]
    fn presentation_feedback_rejects_stale_sessions_and_seek_generations() {
        let queue = VideoOutputQueue::default();
        let session = PlaybackSessionId(1);
        queue.begin_session(session);
        let before_seek = queue.presentation_identity();
        assert!(queue.record_presentation(before_seek, 1_000_000_000));
        assert_eq!(
            queue.snapshot().last_presentation.unwrap().timeline_nsecs,
            1_000_000_000
        );
        queue.discard_pending_frames(session);
        assert_eq!(queue.snapshot().last_presentation, None);
        assert!(!queue.record_presentation(before_seek, 1_040_000_000));
        assert!(queue.record_presentation(queue.presentation_identity(), 20_000_000_000));
        assert_eq!(queue.snapshot().last_presentation.unwrap().sequence, 2);
        queue.begin_session(PlaybackSessionId(2));
        assert!(!queue.record_presentation(before_seek, 1_080_000_000));
        assert_eq!(queue.snapshot().last_presentation, None);
    }

    #[test]
    fn video_output_queue_queues_frames_and_reports_size_changes() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        slot.begin_session(session_id);
        let first = RenderSize {
            width: 2,
            height: 1,
        };
        let second = RenderSize {
            width: 4,
            height: 1,
        };

        assert!(slot.push(
            session_id,
            DecodedFrame {
                size: first,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![1; 8].into()),
            }
        ));
        assert!(slot.push(
            session_id,
            DecodedFrame {
                size: first,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![2; 8].into()),
            }
        ));

        assert_eq!(slot.take_size_change(), Some((session_id, first)));
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![1; 8].into())
        );
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![2; 8].into())
        );
        assert!(slot.take_frame().is_none());

        assert!(slot.push(
            session_id,
            DecodedFrame {
                size: second,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![3; 16].into()),
            }
        ));
        assert_eq!(slot.take_size_change(), Some((session_id, second)));
    }

    #[test]
    fn video_output_queue_drops_oldest_frame_when_vo_queue_is_full() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(session_id);

        for value in 1..=4 {
            let result = slot.push_with_result(
                session_id,
                DecodedFrame {
                    size,
                    pts: None,
                    key_frame: false,
                    pixels: FramePixels::Bgra8(vec![value; 8].into()),
                },
            );
            if value < 4 {
                assert_eq!(result, VideoOutputQueuePushResult::Queued);
            } else {
                assert_eq!(result, VideoOutputQueuePushResult::DroppedOldest);
            }
        }

        let snapshot = slot.snapshot();
        assert_eq!(snapshot.queued_frames, 3);
        assert_eq!(snapshot.queue_capacity, 3);
        assert_eq!(snapshot.dropped_frames, 1);
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![2; 8].into())
        );
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![3; 8].into())
        );
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![4; 8].into())
        );
        assert!(slot.take_frame().is_none());
    }

    #[test]
    fn video_output_queue_can_report_would_block_when_full() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(session_id);

        for value in 1..=3 {
            assert_eq!(
                slot.push_with_policy(
                    session_id,
                    DecodedFrame {
                        size,
                        pts: None,
                        key_frame: false,
                        pixels: FramePixels::Bgra8(vec![value; 8].into()),
                    },
                    VideoOutputQueuePushPolicy::WouldBlock,
                ),
                VideoOutputQueuePushResult::Queued
            );
        }
        let result = slot.push_with_policy(
            session_id,
            DecodedFrame {
                size,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![4; 8].into()),
            },
            VideoOutputQueuePushPolicy::WouldBlock,
        );

        assert!(result.would_block());
        assert_eq!(slot.snapshot().queued_frames, 3);
        assert_eq!(slot.snapshot().dropped_frames, 0);
        assert_eq!(
            slot.take_next_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![1; 8].into())
        );
    }

    #[test]
    fn video_output_queue_can_replace_pending_frame_when_full() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(session_id);

        for value in 1..=3 {
            assert_eq!(
                slot.push_with_policy(
                    session_id,
                    DecodedFrame {
                        size,
                        pts: None,
                        key_frame: false,
                        pixels: FramePixels::Bgra8(vec![value; 8].into()),
                    },
                    VideoOutputQueuePushPolicy::ReplacePending,
                ),
                VideoOutputQueuePushResult::Queued
            );
        }
        let result = slot.push_with_policy(
            session_id,
            DecodedFrame {
                size,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![4; 8].into()),
            },
            VideoOutputQueuePushPolicy::ReplacePending,
        );

        assert!(result.replaced_pending());
        assert_eq!(slot.snapshot().queued_frames, 3);
        assert_eq!(slot.snapshot().dropped_frames, 1);
        assert_eq!(
            slot.take_next_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![1; 8].into())
        );
        assert_eq!(
            slot.take_next_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![2; 8].into())
        );
        assert_eq!(
            slot.take_next_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![4; 8].into())
        );
    }

    #[test]
    fn video_output_queue_rejects_stale_session_frames() {
        let slot = VideoOutputQueue::default();
        let current = PlaybackSessionId(2);
        let stale = PlaybackSessionId(1);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(current);

        assert_eq!(
            slot.push_with_result(
                stale,
                DecodedFrame {
                    size,
                    pts: None,
                    key_frame: false,
                    pixels: FramePixels::Bgra8(vec![1; 8].into()),
                },
            ),
            VideoOutputQueuePushResult::InactiveSession
        );
        assert!(!slot.push(
            stale,
            DecodedFrame {
                size,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![1; 8].into()),
            }
        ));

        assert!(slot.take_frame().is_none());
        assert_eq!(slot.take_size_change(), None);
    }

    #[test]
    fn video_output_queue_applies_render_backpressure_drop_policy_at_vo_boundary() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(session_id);
        slot.update_render_backpressure(RenderBackpressure {
            rendering: true,
            pending_requests: 1,
            last_render_nsecs: 55_000_000,
            average_render_nsecs: 20_000_000,
        });

        let queued = slot
            .admit_frame(
                session_id,
                DecodedFrame {
                    size,
                    pts: None,
                    key_frame: false,
                    pixels: FramePixels::Bgra8(vec![1; 8].into()),
                },
                None,
            )
            .result;
        assert_eq!(queued, VideoOutputQueuePushResult::Queued);

        let dropped = slot
            .admit_frame(
                session_id,
                DecodedFrame {
                    size,
                    pts: None,
                    key_frame: false,
                    pixels: FramePixels::Bgra8(vec![2; 8].into()),
                },
                None,
            )
            .result;
        assert_eq!(dropped, VideoOutputQueuePushResult::DroppedBacklogged);
        assert_eq!(slot.snapshot().dropped_frames, 1);

        let queued = slot
            .admit_frame(
                session_id,
                DecodedFrame {
                    size,
                    pts: None,
                    key_frame: true,
                    pixels: FramePixels::Bgra8(vec![3; 8].into()),
                },
                None,
            )
            .result;
        assert_eq!(queued, VideoOutputQueuePushResult::Queued);
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![1; 8].into())
        );
        assert_eq!(
            slot.take_frame().unwrap().pixels,
            FramePixels::Bgra8(vec![3; 8].into())
        );
    }

    #[test]
    fn video_output_queue_admission_reports_snapshot_transition() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(session_id);
        assert!(slot.push(
            session_id,
            DecodedFrame {
                size,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![1; 8].into()),
            }
        ));

        let admission = slot.admit_frame(
            session_id,
            DecodedFrame {
                size,
                pts: None,
                key_frame: false,
                pixels: FramePixels::Bgra8(vec![2; 8].into()),
            },
            None,
        );

        assert!(admission.accepted());
        assert_eq!(admission.result, VideoOutputQueuePushResult::Queued);
        assert_eq!(admission.before.queued_frames, 1);
        assert_eq!(admission.after.queued_frames, 2);
        assert!(admission.replaced_pending_frame);
    }

    #[test]
    fn video_output_queue_scopes_vulkan_prewarm_to_active_session() {
        let slot = VideoOutputQueue::default();
        let current = PlaybackSessionId(2);
        let stale = PlaybackSessionId(1);
        slot.begin_session(current);
        assert!(
            slot.request_vulkan_prewarm(stale, dummy_vulkan_device(1))
                .is_none()
        );
        assert!(slot.take_vulkan_prewarm().is_none());

        let device = dummy_vulkan_device(2);
        let ticket = slot
            .request_vulkan_prewarm(current, device.clone())
            .expect("active prewarm ticket");

        let (requested_ticket, requested) = slot.take_vulkan_prewarm().unwrap();
        assert_eq!(requested_ticket, ticket);
        assert_eq!(requested_ticket.session_id(), current);
        assert_eq!(requested.key(), device.key());
        assert!(slot.take_vulkan_prewarm().is_none());
        assert_eq!(
            slot.vulkan_prewarm_status(ticket),
            VulkanPrewarmStatus::Pending
        );
        assert!(slot.complete_vulkan_prewarm(ticket, Ok(())));
        assert_eq!(
            slot.vulkan_prewarm_status(ticket),
            VulkanPrewarmStatus::Ready
        );

        slot.discard_pending_frames(current);
        assert_eq!(
            slot.vulkan_prewarm_status(ticket),
            VulkanPrewarmStatus::Stale
        );
    }

    #[test]
    fn automatic_render_failures_are_fenced_across_seeks_and_preserve_forced_errors() {
        let queue = VideoOutputQueue::default();
        let session = PlaybackSessionId(1);
        queue.begin_session(session);
        let original = queue.presentation_identity();
        assert!(!queue.report_hardware_render_error(original, "forced error".into()));
        assert!(queue.take_hardware_render_error(session).is_none());
        queue.set_auto_hardware_fallback(session, true);
        assert!(queue.report_hardware_render_error(original, "map failure".into()));
        assert_eq!(
            queue.take_hardware_render_error(session).as_deref(),
            Some("map failure")
        );
        queue.discard_pending_frames(session);
        assert!(queue.report_hardware_render_error(original, "stale error".into()));
        assert!(queue.take_hardware_render_error(session).is_none());
        let current = queue.presentation_identity();
        assert!(queue.report_hardware_render_error(current, "current error".into()));
        queue.begin_session(PlaybackSessionId(2));
        assert!(queue.take_hardware_render_error(session).is_none());
        assert!(!queue.report_hardware_render_error(
            queue.presentation_identity(),
            "new forced error".into()
        ));
    }

    #[test]
    fn auto_prewarm_failure_is_available_to_the_playback_coordinator() {
        let queue = VideoOutputQueue::default();
        let session = PlaybackSessionId(1);
        queue.begin_session(session);
        queue.set_auto_hardware_fallback(session, true);
        let ticket = queue
            .request_vulkan_prewarm(session, dummy_vulkan_device(1))
            .unwrap();
        assert!(queue.complete_vulkan_prewarm(ticket, Err("import failed".into())));
        assert!(
            queue
                .take_hardware_render_error(session)
                .unwrap()
                .contains("import failed")
        );
        assert_eq!(
            queue.vulkan_prewarm_status(ticket),
            VulkanPrewarmStatus::Failed("import failed".into())
        );
    }

    #[test]
    fn video_output_queue_discards_only_active_session_pending_frames_for_recovery() {
        let slot = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(8);
        let stale_session_id = PlaybackSessionId(7);
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        slot.begin_session(session_id);
        for value in [1_u8, 2_u8] {
            assert!(slot.push(
                session_id,
                DecodedFrame {
                    size,
                    pts: None,
                    key_frame: false,
                    pixels: FramePixels::Bgra8(vec![value; 8].into()),
                },
            ));
        }
        let (_, generation_before_discard) = slot.presentation_identity();

        assert_eq!(slot.discard_pending_frames(stale_session_id), 0);
        assert_eq!(
            slot.presentation_identity(),
            (session_id, generation_before_discard)
        );
        assert_eq!(slot.snapshot().queued_frames, 2);
        assert_eq!(slot.discard_pending_frames(session_id), 2);
        assert_eq!(slot.snapshot().queued_frames, 0);
        assert_eq!(
            slot.presentation_identity(),
            (session_id, generation_before_discard.wrapping_add(1))
        );
    }

    #[test]
    fn render_backpressure_only_drops_non_key_frames_when_backlogged() {
        let spike = RenderBackpressure {
            rendering: true,
            pending_requests: 0,
            last_render_nsecs: 85_000_000,
            average_render_nsecs: 20_000_000,
        };
        assert!(spike.is_backlogged());
        assert!(!spike.should_drop_non_key_frame(1));
        assert!(!spike.should_drop_non_key_frame(2));
        assert!(
            RenderBackpressure {
                pending_requests: 1,
                ..spike
            }
            .should_drop_non_key_frame(1)
        );
        let sustained = RenderBackpressure {
            last_render_nsecs: 35_000_000,
            average_render_nsecs: 33_000_000,
            ..spike
        };
        assert!(!sustained.should_drop_non_key_frame(1));
        assert!(sustained.should_drop_non_key_frame(2));
        assert!(
            !RenderBackpressure {
                rendering: false,
                ..sustained
            }
            .should_drop_non_key_frame(2)
        );
    }

    fn dummy_vulkan_device(device: usize) -> std::sync::Arc<VulkanDecodeDevice> {
        std::sync::Arc::new(VulkanDecodeDevice {
            device_ref: FfmpegAvBufferRef {
                ptr: ptr::null_mut(),
            },
            instance: 0,
            get_proc_addr: 0,
            physical_device: 0,
            device,
            extensions: 0,
            num_extensions: 0,
            features: 0,
            queue_flags: 0,
            queues: VulkanDecodeQueues {
                graphics: VulkanDecodeQueue { index: 0, count: 1 },
                compute: None,
                transfer: None,
            },
        })
    }
}
