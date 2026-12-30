use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use crate::BgraImage;
use anyhow::{Result, anyhow};

#[cfg(not(target_os = "macos"))]
use anyhow::Context;
#[cfg(not(target_os = "macos"))]
use ffmpeg_sys_next as ffi;
#[cfg(not(target_os = "macos"))]
use std::{collections::HashSet, ffi::CStr, os::raw::c_int, slice};

use super::render_host::{
    DecodedFrame, FramePixels, FramePts, PlaybackSessionId, RenderBackpressure, RenderSize,
    VideoOutputQueue, VideoOutputQueueSnapshot, VulkanDecodeDevice, VulkanPrewarmTicket,
};
#[cfg(not(target_os = "macos"))]
use super::{
    libplacebo::{
        LibplaceboToneMapper,
        timing::{self, RenderStats, RenderTiming, Stage},
    },
    render_host::{
        PooledBytes, RawVideoFormat, RawVideoFrame, RawVideoPlane, RawVideoPlanes, VulkanVideoFrame,
    },
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::CoreVideoFrame;

mod completion;
use completion::Completion;
#[cfg(not(target_os = "macos"))]
use completion::Submission;

/// Video worker totals for this presenter, excluding UI and subtitle textures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoOutputStats {
    pub last_input: Option<&'static str>,
    pub last_output: Option<&'static str>,
    pub dma_buf_frames: u64,
    pub dma_buf_imports: u64,
    #[cfg(target_os = "windows")]
    pub win32_frames: u64,
    #[cfg(target_os = "windows")]
    pub win32_imports: u64,
    #[cfg(target_os = "macos")]
    pub core_video_frames: u64,
    #[cfg(target_os = "macos")]
    pub native_frames: u64,
    #[cfg(target_os = "macos")]
    pub last_signal: Option<&'static str>,
    /// Explicit AVFrame downloads only. Software BGRA output is independent.
    #[cfg(target_os = "macos")]
    pub copyback_frames: u64,
    /// Downloaded YUV payload, excluding row padding.
    #[cfg(target_os = "macos")]
    pub copyback_bytes: u64,
    #[cfg(target_os = "macos")]
    pub last_transfer_error: Option<i32>,
    pub bgra_frames: u64,
    pub bgra_bytes: u64,
}

impl VideoOutputStats {
    fn record(&mut self, input: &'static str, frame: &PresentedFrame) {
        self.last_input = Some(input);
        self.last_output = Some(frame.output_name());
        match frame {
            #[cfg(target_os = "macos")]
            PresentedFrame::CoreVideo(surface) => {
                self.core_video_frames += 1;
                self.native_frames += u64::from(surface.is_native());
            }
            PresentedFrame::Bgra(image) => {
                self.bgra_frames += 1;
                self.bgra_bytes += image.bytes().len() as u64;
            }
            #[cfg(target_os = "linux")]
            PresentedFrame::DmaBuf(frame) => {
                self.dma_buf_frames += 1;
                self.dma_buf_imports += u64::from(frame.imported);
            }
            #[cfg(target_os = "windows")]
            PresentedFrame::Win32(frame) => {
                self.win32_frames += 1;
                self.win32_imports += u64::from(frame.imported);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoPresenterSnapshot {
    pub output: VideoOutputStats,
    pub queued: usize,
    pub queue_capacity: usize,
    pub rendering: bool,
    pub ready: bool,
    pub pending_render_requests: usize,
    pub last_render_ms: f64,
    pub average_render_ms: f64,
    pub dropped_frames: u64,
    pub blocked_on: Option<&'static str>,
}

impl VideoPresenterSnapshot {
    pub fn needs_animation_frame(&self) -> bool {
        self.queued > 0 || self.rendering || self.ready || self.pending_render_requests > 0
    }
}

/// Opaque connection from a playback backend to its video presenter.
///
/// The queue, native frames, GPU handles and scheduling operations are private.
/// Obtain this handle from [`crate::BackendControl::video_output`].
///
/// Consumers cannot remove frames or change queue generations:
/// ```compile_fail
/// fn drain(output: tiny_playback::VideoOutput) {
///     output.take_next_frame();
/// }
/// ```
#[derive(Clone)]
pub struct VideoOutput {
    queue: VideoOutputQueue,
}

impl VideoOutput {
    pub(crate) fn new(queue: VideoOutputQueue) -> Self {
        Self { queue }
    }
}

/// Choose a presentation backend. The default uses owned BGRA images.
#[derive(Clone, Default)]
pub struct VideoDestination {
    #[cfg(target_os = "macos")]
    core_video: bool,
    #[cfg(target_os = "macos")]
    transfer_sdr: bool,
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fail_transfer: bool,
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) missing_iosurface: bool,
    #[cfg(target_os = "linux")]
    output: Option<Arc<dyn crate::DmaBufOutput>>,
    #[cfg(target_os = "linux")]
    playback: crate::libplacebo::scaling::Playback,
    #[cfg(target_os = "windows")]
    output: Option<Arc<dyn crate::Win32Output>>,
}

#[cfg(target_os = "linux")]
impl VideoDestination {
    pub fn dma_buf(output: impl crate::DmaBufOutput + 'static) -> Self {
        Self {
            output: Some(Arc::new(output)),
            playback: Default::default(),
        }
    }

    /// Enable adaptive scaling and deadline selection for active fullscreen playback.
    #[must_use]
    pub fn fullscreen_playback(mut self) -> Self {
        self.playback.fullscreen = true;
        self
    }

    /// Keep the previous pool available and reduce scaling work during a resize.
    #[must_use]
    pub fn during_resize(mut self) -> Self {
        self.playback.resizing = true;
        self
    }
}

#[cfg(target_os = "windows")]
impl VideoDestination {
    pub fn win32(output: impl crate::Win32Output + 'static) -> Self {
        Self {
            output: Some(Arc::new(output)),
        }
    }
}

#[cfg(target_os = "macos")]
impl VideoDestination {
    /// Request the compatibility pixel-transfer path for SDR comparisons.
    pub fn core_video_transfer() -> Self {
        Self {
            transfer_sdr: true,
            ..Self::core_video()
        }
    }

    /// Preserve the original buffers when they can be sampled by Metal.
    pub fn core_video() -> Self {
        Self {
            core_video: true,
            ..Self::default()
        }
    }
}

/// A CPU image or a reference to a reusable GPU texture.
#[derive(Debug)]
pub enum PresentedFrame {
    Bgra(BgraImage),
    #[cfg(target_os = "macos")]
    CoreVideo(CoreVideoFrame),
    #[cfg(target_os = "linux")]
    DmaBuf(crate::DmaBufFrame),
    #[cfg(target_os = "windows")]
    Win32(crate::Win32Frame),
}

impl PresentedFrame {
    fn output_name(&self) -> &'static str {
        match self {
            Self::Bgra(_) => "CPU BGRA",
            #[cfg(target_os = "macos")]
            Self::CoreVideo(frame) => frame.output_name(),
            #[cfg(target_os = "linux")]
            Self::DmaBuf(_) => "DMA-BUF",
            #[cfg(target_os = "windows")]
            Self::Win32(_) => "D3D11",
        }
    }
}

pub struct VideoPresenter {
    wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    vo_queue: VideoOutputQueue,
    render_worker: VideoRenderWorker,
    last_seen_session_id: PlaybackSessionId,
    last_seen_presentation_generation: u64,
    // A discard invalidates the entire FIFO, including unfinished imports.
    latest_generation: u64,
}

impl VideoPresenter {
    pub fn new(output: VideoOutput) -> Result<Self> {
        let vo_queue = output.queue;
        let (last_seen_session_id, last_seen_presentation_generation) =
            vo_queue.presentation_identity();
        let render_worker = VideoRenderWorker::spawn(vo_queue.clone());
        Ok(Self {
            wakeup: None,
            vo_queue,
            render_worker,
            last_seen_session_id,
            last_seen_presentation_generation,
            latest_generation: 0,
        })
    }

    /// Wake a consumer when a frame or prewarm request is queued, or a worker
    /// result becomes available. The callback can run on either producer thread
    /// and must only signal work, without blocking. Poll once after registration
    /// to drain existing work. Backend control events still require polling.
    pub fn set_wakeup(&mut self, wakeup: impl Fn() + Send + Sync + 'static) {
        let wakeup: Arc<dyn Fn() + Send + Sync> = Arc::new(wakeup);
        self.vo_queue.set_presenter_wakeup(Arc::downgrade(&wakeup));
        self.wakeup = Some(wakeup);
    }

    pub fn prewarm_if_needed(&mut self) {
        self.sync_vo_queue_session();
        while let Some((ticket, device)) = self.vo_queue.take_vulkan_prewarm() {
            self.render_worker.prewarm_vulkan(ticket, device);
        }
    }

    /// Best-effort Linux VA-API shader warmup for a known, fitted viewport.
    /// This does not submit a media frame or advance presentation feedback.
    #[cfg(target_os = "linux")]
    pub fn prewarm_copyback(&mut self, info: &crate::PlaybackVideoInfo, output: RenderSize) {
        let Some(target) = LibplaceboToneMapper::cold_copyback_target(info, output) else {
            return;
        };
        self.sync_vo_queue_session();
        let state = &self.render_worker.state;
        let mut slot = state.slot.lock().expect("video render worker poisoned");
        if !slot.shader_requested
            && slot.can_accept_render()
            && slot.completed_frames == 0
            && slot.prewarm_request.is_none()
            && slot.pending_imports == 0
        {
            slot.shader_requested = true;
            slot.shader_prewarm = Some(target);
            state.ready.notify_one();
        }
    }

    pub fn render_if_needed(&mut self, size: RenderSize) -> Result<Option<BgraImage>> {
        Ok(self
            .render_frame(size, VideoDestination::default())?
            .and_then(|frame| match frame {
                PresentedFrame::Bgra(image) => Some(image),
                #[cfg(target_os = "macos")]
                PresentedFrame::CoreVideo(_) => None,
                #[cfg(target_os = "linux")]
                PresentedFrame::DmaBuf(_) => None,
                #[cfg(target_os = "windows")]
                PresentedFrame::Win32(_) => None,
            }))
    }

    /// Request platform-native presentation. Software output may still return BGRA.
    pub fn render_frame(
        &mut self,
        size: RenderSize,
        destination: VideoDestination,
    ) -> Result<Option<PresentedFrame>> {
        self.sync_vo_queue_session();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let epoch = destination.output.as_ref().map(|output| output.epoch());
        let mut ready_frame = self.take_ready_frame()?;

        // Give the consumer a chance to replace its previous scene lease
        // before rendering another frame into the same three-slot pool.
        #[cfg(target_os = "linux")]
        let delivering_texture = matches!(ready_frame, Some((PresentedFrame::DmaBuf(_), _)));
        #[cfg(not(target_os = "linux"))]
        let delivering_texture = false;
        if delivering_texture {
            if self.vo_queue.snapshot().queued_frames != 0 {
                self.vo_queue.wake_presenter();
            }
        } else {
            // Releasing decoded surfaces can take driver locks. Retire
            // expired frames after both the worker and VO locks are released.
            let mut retired = Vec::new();
            self.render_worker.state.enqueue_with(|| {
                #[cfg(target_os = "linux")]
                let realtime = destination.output.is_some()
                    && (destination.playback.fullscreen || destination.playback.resizing);
                #[cfg(not(target_os = "linux"))]
                let realtime = false;
                let (frame, timing, drops) =
                    self.vo_queue
                        .take_for_render(Instant::now(), realtime, &mut retired)?;
                #[cfg(target_os = "linux")]
                let destination = {
                    let mut destination = destination;
                    destination.playback.budget = timing.map(|t| t.budget);
                    destination.playback.drops = drops;
                    destination
                };
                #[cfg(not(target_os = "linux"))]
                let _ = (timing, drops);
                Some(VideoRenderRequest {
                    generation: self.latest_generation,
                    frame,
                    output_size: size,
                    destination,
                })
            });
            if !retired.is_empty() {
                tracing::debug!(
                    expired = retired.len(),
                    "VO skipped expired frames before rendering"
                );
            }
        }
        self.update_render_backpressure();

        if ready_frame.is_none() {
            ready_frame = self.take_ready_frame()?;
        }
        self.update_render_backpressure();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        if let Some((frame, _)) = &ready_frame
            && match frame {
                PresentedFrame::Bgra(_) => false,
                #[cfg(target_os = "linux")]
                PresentedFrame::DmaBuf(frame) => Some(frame.epoch) != epoch,
                #[cfg(target_os = "windows")]
                PresentedFrame::Win32(frame) => Some(frame.epoch) != epoch,
            }
        {
            tracing::debug!("discarding frame from retired output device");
            return Ok(None);
        }
        Ok(ready_frame.map(|(frame, pts)| {
            if let Some(pts) = pts {
                self.vo_queue.record_presentation(
                    (
                        self.last_seen_session_id,
                        self.last_seen_presentation_generation,
                    ),
                    pts.nsecs,
                );
            }
            frame
        }))
    }

    fn take_ready_frame(&self) -> Result<Option<(PresentedFrame, Option<FramePts>)>> {
        match self.render_worker.take_ready_frame(self.latest_generation) {
            Err(error)
                if self.vo_queue.report_hardware_render_error(
                    (
                        self.last_seen_session_id,
                        self.last_seen_presentation_generation,
                    ),
                    format!(
                        "{} 视频渲染失败：{error:#}",
                        if cfg!(target_os = "macos") {
                            "VideoToolbox"
                        } else {
                            "Vulkan"
                        }
                    ),
                ) =>
            {
                Ok(None)
            }
            result => result,
        }
    }

    pub fn discard_pending_frames(&mut self) {
        self.latest_generation = self.latest_generation.wrapping_add(1);
        self.render_worker.discard_pending_requests();
        let _ = self.render_worker.take_ready_frame(self.latest_generation);
        self.update_render_backpressure();
    }

    pub fn snapshot(&self) -> VideoPresenterSnapshot {
        let vo_snapshot = self.vo_queue.snapshot();
        let render_snapshot = self.render_worker.snapshot();
        video_presenter_snapshot(vo_snapshot, render_snapshot)
    }

    fn sync_vo_queue_session(&mut self) {
        let (active_session_id, presentation_generation) = self.vo_queue.presentation_identity();
        if active_session_id == self.last_seen_session_id
            && presentation_generation == self.last_seen_presentation_generation
        {
            return;
        }
        self.last_seen_session_id = active_session_id;
        self.last_seen_presentation_generation = presentation_generation;
        self.discard_pending_frames();
    }

    fn update_render_backpressure(&self) {
        self.vo_queue
            .update_render_backpressure(self.render_worker.backpressure());
    }
}

struct VideoRenderWorker {
    state: Arc<VideoRenderState>,
    results: Receiver<VideoRenderResult>,
    handle: Option<thread::JoinHandle<()>>,
}

struct VideoRenderState {
    slot: Mutex<VideoRenderSlot>,
    ready: Condvar,
}

#[derive(Default)]
struct VideoRenderSlot {
    output: VideoOutputStats,
    requests: VecDeque<VideoRenderRequest>,
    prewarm_request: Option<(VulkanPrewarmTicket, Arc<VulkanDecodeDevice>)>,
    #[cfg(target_os = "linux")]
    shader_prewarm: Option<RenderSize>,
    #[cfg(target_os = "linux")]
    shader_requested: bool,
    rendering: bool,
    shutdown: bool,
    ready_results: usize,
    // Only initial DMA-BUF acquisitions may be pending. Keep one of three
    // output slots available for the image currently held by the window.
    pending_imports: usize,
    spare_slot: bool,
    #[cfg(target_os = "linux")]
    discard_imports: bool,
    last_render_duration: Duration,
    average_render_duration: Duration,
    completed_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoRenderEnqueueResult {
    Queued,
    WouldBlock,
}

struct VideoRenderRequest {
    generation: u64,
    frame: DecodedFrame,
    output_size: RenderSize,
    destination: VideoDestination,
}

struct VideoRenderResult {
    generation: u64,
    pts: Option<FramePts>,
    frame: std::result::Result<PresentedFrame, String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VideoRenderWorkerSnapshot {
    output: VideoOutputStats,
    rendering: bool,
    pending_requests: usize,
    ready_results: usize,
    last_render_nsecs: u64,
    average_render_nsecs: u64,
}

enum VideoRenderWork {
    Render(VideoRenderRequest),
    #[cfg(target_os = "linux")]
    WarmShaders(RenderSize),
    #[cfg(target_os = "linux")]
    PollImports,
    #[cfg(target_os = "linux")]
    PollRetirements,
    #[cfg(target_os = "linux")]
    DiscardImports,
    Prewarm {
        ticket: VulkanPrewarmTicket,
        device: Arc<VulkanDecodeDevice>,
    },
}

#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct VulkanDirectFallbackKey {
    device: usize,
    format: RawVideoFormat,
}

#[cfg(not(target_os = "macos"))]
impl VulkanDirectFallbackKey {
    fn new(frame: &VulkanVideoFrame) -> Self {
        Self {
            device: frame.device.key(),
            format: frame.format,
        }
    }
}

impl VideoRenderWorker {
    fn spawn(vo_queue: VideoOutputQueue) -> Self {
        let (result_tx, result_rx) = mpsc::channel();
        let state = Arc::new(VideoRenderState {
            slot: Mutex::new(VideoRenderSlot::default()),
            ready: Condvar::new(),
        });
        let worker_state = state.clone();

        let handle = thread::Builder::new()
            .name("tiny-video-render".to_string())
            .spawn(move || {
                #[cfg(not(target_os = "macos"))]
                let (mut tone_mapper, mut vulkan_direct_fallback, mut stats, mut frame_number) =
                    (None, HashSet::new(), RenderStats::default(), 0_u64);
                #[cfg(target_os = "macos")]
                let mut renderer = macos::Renderer::default();
                #[cfg(target_os = "linux")]
                let mut pending = VecDeque::<Completion>::new();
                loop {
                    #[cfg(target_os = "linux")]
                    let poll_retirements = tone_mapper
                        .as_ref()
                        .is_some_and(LibplaceboToneMapper::has_pending_retirements);
                    #[cfg(not(target_os = "linux"))]
                    let poll_retirements = false;
                    let Some(work) = worker_state.take_work(poll_retirements) else {
                        break;
                    };
                    let completed = match work {
                        VideoRenderWork::Render(request) => {
                            #[cfg(target_os = "macos")]
                            let completed = Completion::render(request, &mut renderer);
                            #[cfg(not(target_os = "macos"))]
                            let completed = {
                                frame_number = frame_number.wrapping_add(1);
                                Completion::render(
                                    request,
                                    frame_number,
                                    &mut tone_mapper,
                                    &mut vulkan_direct_fallback,
                                )
                            };
                            #[cfg(target_os = "linux")]
                            let completed = {
                                if let Some(mapper) = &tone_mapper {
                                    mapper.publish_upload_pool(&vo_queue.upload_link);
                                }
                                let mut completed = completed;
                                // A subsequent result, even CPU fallback, cannot
                                // overtake a texture that is still being acquired.
                                if !pending.is_empty()
                                    || !completed
                                        .poll_import(&mut tone_mapper, &mut vulkan_direct_fallback)
                                {
                                    completed.suspend();
                                    let spare = completed.awaiting_import()
                                        && tone_mapper.as_mut().is_some_and(
                                            LibplaceboToneMapper::has_spare_output_slot,
                                        );
                                    pending.push_back(completed);
                                    worker_state.defer_render(spare);
                                    vo_queue.wake_presenter();
                                    continue;
                                }
                                completed
                            };
                            completed
                        }
                        #[cfg(target_os = "linux")]
                        VideoRenderWork::PollImports => {
                            let first = pending.front_mut().expect("missing pending import");
                            if !first.poll_import(&mut tone_mapper, &mut vulkan_direct_fallback) {
                                first.suspend();
                                continue;
                            }
                            pending.pop_front().unwrap()
                        }
                        #[cfg(target_os = "linux")]
                        VideoRenderWork::PollRetirements => {
                            if let Some(mapper) = &mut tone_mapper {
                                mapper.poll_retirements(&mut RenderTiming::default());
                            }
                            continue;
                        }
                        #[cfg(target_os = "linux")]
                        VideoRenderWork::DiscardImports => {
                            pending.clear();
                            if let Some(mapper) = &mut tone_mapper {
                                mapper.cancel_imports();
                            }
                            vo_queue.wake_presenter();
                            continue;
                        }
                        #[cfg(target_os = "linux")]
                        VideoRenderWork::WarmShaders(target) => {
                            let started = Instant::now();
                            let ok = LibplaceboToneMapper::warm_copyback_shaders(target).is_ok();
                            tracing::debug!(
                                ok,
                                ?target,
                                elapsed_ms = started.elapsed().as_secs_f64() * 1000.,
                                "finished speculative VA-API shader warmup"
                            );
                            continue;
                        }
                        VideoRenderWork::Prewarm { ticket, device } => {
                            let started = Instant::now();
                            #[cfg(target_os = "macos")]
                            let result: Result<(), String> = {
                                drop(device);
                                Err("macOS 不支持 Vulkan 预热".into())
                            };
                            #[cfg(not(target_os = "macos"))]
                            let result = prewarm_vulkan_tone_mapper(&mut tone_mapper, device)
                                .map_err(|error| error.to_string());
                            if let Err(error) = &result {
                                tracing::warn!(
                                    %error,
                                    session_id = ?ticket.session_id(),
                                    device = ticket.device_key(),
                                    "failed to prewarm Vulkan video renderer"
                                );
                            }
                            worker_state.finish_prewarm(started.elapsed(), result.is_ok());
                            let accepted = vo_queue.complete_vulkan_prewarm(ticket, result);
                            vo_queue.wake_presenter();
                            tracing::debug!(
                                session_id = ?ticket.session_id(),
                                device = ticket.device_key(),
                                accepted,
                                "completed Vulkan video renderer prewarm request"
                            );
                            continue;
                        }
                    };
                    if !completed.publish(
                        &worker_state,
                        &result_tx,
                        &vo_queue,
                        #[cfg(not(target_os = "macos"))]
                        &mut stats,
                    ) {
                        break;
                    }
                }
                #[cfg(not(target_os = "macos"))]
                stats.flush();
            })
            .expect("failed to spawn video render worker");

        Self {
            state,
            results: result_rx,
            handle: Some(handle),
        }
    }

    fn take_ready_frame(
        &self,
        latest_generation: u64,
    ) -> Result<Option<(PresentedFrame, Option<FramePts>)>> {
        while let Ok(result) = self.results.try_recv() {
            self.state.consume_ready_result();
            if result.generation != latest_generation {
                tracing::trace!(
                    generation = result.generation,
                    latest_generation,
                    rendered_pts = ?result.pts.map(|pts| pts.nsecs),
                    "discarding stale rendered video frame"
                );
                continue;
            }
            return result
                .frame
                .map(|frame| Some((frame, result.pts)))
                .map_err(|error| anyhow!(error));
        }
        Ok(None)
    }

    #[cfg(test)]
    fn enqueue_render(&self, request: VideoRenderRequest) -> VideoRenderEnqueueResult {
        self.state.enqueue_render(request)
    }

    fn prewarm_vulkan(&self, ticket: VulkanPrewarmTicket, device: Arc<VulkanDecodeDevice>) {
        let mut slot = self
            .state
            .slot
            .lock()
            .expect("video render worker poisoned");
        if slot.shutdown {
            return;
        }
        let should_notify = !slot.rendering && slot.prewarm_request.is_none();
        slot.prewarm_request = Some((ticket, device));
        if should_notify {
            self.state.ready.notify_one();
        }
    }

    fn discard_pending_requests(&self) {
        let mut slot = self
            .state
            .slot
            .lock()
            .expect("video render worker poisoned");
        #[cfg(target_os = "linux")]
        {
            slot.shader_prewarm = None;
            slot.discard_imports = true;
            self.state.ready.notify_one();
        }
        let discarded = (
            std::mem::take(&mut slot.requests),
            slot.prewarm_request.take(),
        );
        drop(slot);
        drop(discarded);
    }

    fn backpressure(&self) -> RenderBackpressure {
        let snapshot = self.snapshot();
        RenderBackpressure {
            rendering: snapshot.rendering,
            pending_requests: snapshot.pending_requests,
            last_render_nsecs: snapshot.last_render_nsecs,
            average_render_nsecs: snapshot.average_render_nsecs,
        }
    }

    fn snapshot(&self) -> VideoRenderWorkerSnapshot {
        self.state.snapshot()
    }
}

fn video_presenter_snapshot(
    vo_snapshot: VideoOutputQueueSnapshot,
    render_snapshot: VideoRenderWorkerSnapshot,
) -> VideoPresenterSnapshot {
    let vo_waiting_for_render = render_snapshot.rendering && vo_snapshot.queued_frames > 0;
    let blocked_on = if render_snapshot.pending_requests > 0 || vo_waiting_for_render {
        Some("render_worker")
    } else {
        vo_snapshot.blocked_on()
    };
    VideoPresenterSnapshot {
        output: render_snapshot.output,
        queued: vo_snapshot.queued_frames,
        queue_capacity: vo_snapshot.queue_capacity,
        rendering: render_snapshot.rendering,
        ready: render_snapshot.ready_results > 0,
        pending_render_requests: render_snapshot.pending_requests,
        last_render_ms: render_snapshot.last_render_nsecs as f64 / 1_000_000.0,
        average_render_ms: render_snapshot.average_render_nsecs as f64 / 1_000_000.0,
        dropped_frames: vo_snapshot.dropped_frames,
        blocked_on,
    }
}

impl Drop for VideoRenderWorker {
    fn drop(&mut self) {
        {
            let mut slot = self
                .state
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.shutdown = true;
            let discarded = (
                std::mem::take(&mut slot.requests),
                slot.prewarm_request.take(),
            );
            self.state.ready.notify_one();
            drop(slot);
            drop(discarded);
        }
        // Release the slot lock before joining: an in-flight render still
        // publishes its result and drops its libplacebo/Vulkan resources.
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl VideoRenderSlot {
    fn can_accept_render(&self) -> bool {
        !self.shutdown
            && !self.rendering
            && self.ready_results == 0
            && self.requests.is_empty()
            && (self.pending_imports == 0 || (self.pending_imports == 1 && self.spare_slot))
    }
}

impl VideoRenderState {
    // The first import can finish while the UI is looking for another
    // frame. Admit and dequeue under one lock so a rejected request never
    // consumes a frame from the VO queue.
    fn enqueue_with(
        &self,
        request: impl FnOnce() -> Option<VideoRenderRequest>,
    ) -> VideoRenderEnqueueResult {
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        if !slot.can_accept_render() {
            return VideoRenderEnqueueResult::WouldBlock;
        }
        let Some(request) = request() else {
            return VideoRenderEnqueueResult::WouldBlock;
        };
        slot.requests.push_back(request);
        self.ready.notify_one();
        VideoRenderEnqueueResult::Queued
    }

    #[cfg(test)]
    fn enqueue_render(&self, request: VideoRenderRequest) -> VideoRenderEnqueueResult {
        self.enqueue_with(|| Some(request))
    }

    #[cfg(test)]
    fn can_accept_render(&self) -> bool {
        self.slot.lock().unwrap().can_accept_render()
    }

    #[cfg(target_os = "linux")]
    fn defer_render(&self, spare_slot: bool) {
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        slot.pending_imports += 1;
        slot.spare_slot = spare_slot;
        slot.rendering = false;
    }

    fn take_work(&self, poll_retirements: bool) -> Option<VideoRenderWork> {
        #[cfg(not(target_os = "linux"))]
        let _ = poll_retirements;
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        loop {
            if slot.shutdown {
                return None;
            }
            #[cfg(target_os = "linux")]
            if std::mem::take(&mut slot.discard_imports) && slot.pending_imports > 0 {
                slot.pending_imports = 0;
                return Some(VideoRenderWork::DiscardImports);
            }
            // A request may arrive while a poll is outside the lock. Publish
            // at most one result per wake, even when that poll just succeeded.
            if slot.ready_results == 0
                && let Some(request) = slot.requests.pop_front()
            {
                #[cfg(target_os = "linux")]
                {
                    slot.shader_prewarm = None;
                }
                slot.rendering = true;
                return Some(VideoRenderWork::Render(request));
            }
            if let Some((ticket, device)) = slot.prewarm_request.take() {
                #[cfg(target_os = "linux")]
                {
                    slot.shader_prewarm = None;
                }
                slot.rendering = true;
                return Some(VideoRenderWork::Prewarm { ticket, device });
            }
            slot.rendering = false;
            #[cfg(target_os = "linux")]
            if let Some(target) = slot.shader_prewarm.take() {
                // Leave room to enqueue a real frame while the driver compiles.
                return Some(VideoRenderWork::WarmShaders(target));
            }
            #[cfg(target_os = "linux")]
            let poll_imports = slot.pending_imports != 0 && slot.ready_results == 0;
            #[cfg(target_os = "linux")]
            if poll_retirements || poll_imports {
                // After pause or EOF, reclaim VA surfaces and retired output
                // semaphores without a new frame. Delivery takes priority.
                let delay = Duration::from_millis(if poll_imports { 1 } else { 50 });
                let (next, timeout) = self
                    .ready
                    .wait_timeout(slot, delay)
                    .expect("video render worker poisoned");
                if timeout.timed_out()
                    && !next.shutdown
                    && !next.discard_imports
                    && next.requests.is_empty()
                    && next.prewarm_request.is_none()
                {
                    return Some(if poll_imports {
                        VideoRenderWork::PollImports
                    } else {
                        VideoRenderWork::PollRetirements
                    });
                }
                slot = next;
                continue;
            }
            slot = self.ready.wait(slot).expect("video render worker poisoned");
        }
    }

    fn finish_render(
        &self,
        render_duration: Duration,
        pts: Option<FramePts>,
        #[cfg(not(target_os = "macos"))] input: &'static str,
        #[cfg(target_os = "macos")] input: impl Into<macos::RenderInput>,
        frame: Option<&PresentedFrame>,
    ) {
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        #[cfg(target_os = "macos")]
        let input = input.into().record(&mut slot.output);
        if let Some(frame) = frame {
            slot.output.record(input, frame);
        }
        slot.pending_imports = slot.pending_imports.saturating_sub(1);
        // Reserve the completed result under the same lock as the state
        // transition so an intervening UI poll cannot request more work
        // before the result reaches the channel.
        slot.ready_results = slot.ready_results.saturating_add(1);
        slot.rendering = false;
        slot.completed_frames = slot.completed_frames.saturating_add(1);
        slot.last_render_duration = render_duration;
        slot.average_render_duration = if slot.completed_frames == 1 {
            render_duration
        } else {
            let previous = slot.average_render_duration.as_nanos();
            let next = render_duration.as_nanos();
            Duration::from_nanos(u64::try_from((previous * 7 + next) / 8).unwrap_or(u64::MAX))
        };
        if slot.completed_frames == 1 || slot.completed_frames.is_multiple_of(60) {
            tracing::debug!(
                frame_count = slot.completed_frames,
                rendered_pts = ?pts.map(|pts| pts.nsecs),
                render_ms = render_duration.as_secs_f64() * 1000.0,
                average_render_ms = slot.average_render_duration.as_secs_f64() * 1000.0,
                succeeded = frame.is_some(),
                output = ?slot.output,
                "completed video render attempt"
            );
        }
    }

    fn finish_prewarm(&self, duration: Duration, succeeded: bool) {
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        slot.rendering = false;
        tracing::debug!(
            prewarm_ms = duration.as_secs_f64() * 1000.0,
            succeeded,
            "completed Vulkan video renderer prewarm"
        );
    }

    #[cfg(test)]
    fn record_ready_result(&self) {
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        slot.ready_results = slot.ready_results.saturating_add(1);
    }

    fn consume_ready_result(&self) {
        let mut slot = self.slot.lock().expect("video render worker poisoned");
        slot.ready_results = slot.ready_results.saturating_sub(1);
        if slot.pending_imports > 0 || !slot.requests.is_empty() {
            self.ready.notify_one();
        }
    }

    fn snapshot(&self) -> VideoRenderWorkerSnapshot {
        let slot = self.slot.lock().expect("video render worker poisoned");
        VideoRenderWorkerSnapshot {
            output: slot.output,
            rendering: slot.rendering,
            pending_requests: slot.requests.len() + slot.pending_imports,
            ready_results: slot.ready_results,
            last_render_nsecs: duration_to_nsecs(slot.last_render_duration),
            average_render_nsecs: duration_to_nsecs(slot.average_render_duration),
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn prewarm_vulkan_tone_mapper(
    tone_mapper: &mut Option<LibplaceboToneMapper>,
    device: Arc<VulkanDecodeDevice>,
) -> Result<()> {
    if tone_mapper
        .as_ref()
        .is_none_or(|mapper| !mapper.matches_vulkan_decode_device(&device))
    {
        *tone_mapper = Some(LibplaceboToneMapper::new_for_vulkan_decode(device)?);
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn render_video_frame(
    tone_mapper: &mut Option<LibplaceboToneMapper>,
    vulkan_direct_fallback: &mut HashSet<VulkanDirectFallbackKey>,
    request: VideoRenderRequest,
    timing: &mut RenderTiming,
) -> Result<Submission> {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if let Some(output) = &request.destination.output {
        let mapper = match &request.frame.pixels {
            FramePixels::Bgra8(_) => None,
            FramePixels::RawVideo(_) => {
                if tone_mapper.is_none() {
                    *tone_mapper = Some(LibplaceboToneMapper::new()?);
                }
                tone_mapper.as_mut()
            }
            FramePixels::DmaBufVideo(input) => {
                prewarm_vulkan_tone_mapper(tone_mapper, input.device.clone())?;
                tone_mapper.as_mut()
            }
            FramePixels::VulkanVideo(input)
                if !vulkan_direct_fallback.contains(&VulkanDirectFallbackKey::new(input)) =>
            {
                // The existing CPU path below owns the decode fallback policy.
                prewarm_vulkan_tone_mapper(tone_mapper, input.device.clone())
                    .ok()
                    .and(tone_mapper.as_mut())
            }
            FramePixels::VulkanVideo(_) => None,
        };
        if let Some(mapper) = mapper
            && let Some(frame) = mapper.render_external(
                &request.frame,
                request.output_size,
                output.as_ref(),
                #[cfg(target_os = "linux")]
                request.destination.playback,
                #[cfg(target_os = "linux")]
                request.generation,
                timing,
            )?
        {
            #[cfg(target_os = "linux")]
            return Ok(Submission::dma_buf(frame, request));
            #[cfg(target_os = "windows")]
            return Ok(Submission::ready(PresentedFrame::Win32(frame)));
        }
    }
    timing.enter(Stage::Other);
    render_bgra_frame(tone_mapper, vulkan_direct_fallback, request, timing)
        .map(|image| Submission::ready(PresentedFrame::Bgra(image)))
}

#[cfg(not(target_os = "macos"))]
fn render_bgra_frame(
    tone_mapper: &mut Option<LibplaceboToneMapper>,
    vulkan_direct_fallback: &mut HashSet<VulkanDirectFallbackKey>,
    request: VideoRenderRequest,
    timing: &mut RenderTiming,
) -> Result<BgraImage> {
    // A long run of fallback frames may never leave the worker idle.
    #[cfg(target_os = "linux")]
    if let Some(mapper) = tone_mapper {
        mapper.poll_retirements(timing);
        timing.enter(Stage::Other);
    }
    let frame_pts = request.frame.pts;

    match request.frame.pixels {
        FramePixels::Bgra8(pixels) => BgraImage::new(
            pixels.into_vec(),
            request.frame.size.width,
            request.frame.size.height,
        ),
        FramePixels::RawVideo(raw) => {
            let source_size = request.frame.size;
            if tone_mapper.is_none() {
                *tone_mapper = Some(LibplaceboToneMapper::new()?);
            }
            let pixels = tone_mapper
                .as_mut()
                .expect("tone mapper initialized")
                .tone_map_to_bgra8(&raw, source_size, request.output_size, timing)
                .with_context(|| match frame_pts {
                    Some(pts) => format!("渲染视频帧失败（PTS {}ns）", pts.nsecs),
                    None => "渲染视频帧失败".to_string(),
                })?;
            BgraImage::new(
                pixels,
                request.output_size.width,
                request.output_size.height,
            )
        }
        FramePixels::VulkanVideo(vulkan) => {
            let source_size = request.frame.size;
            render_vulkan_video_frame(
                tone_mapper,
                vulkan_direct_fallback,
                vulkan,
                source_size,
                request.output_size,
                frame_pts,
                timing,
            )
        }
        FramePixels::DmaBufVideo(dmabuf) => {
            prewarm_vulkan_tone_mapper(tone_mapper, dmabuf.device.clone())?;
            let pixels = tone_mapper
                .as_mut()
                .expect("tone mapper initialized")
                .tone_map_dmabuf_to_bgra8(&dmabuf, request.frame.size, request.output_size, timing)
                .context("VA-API/Vulkan DMA-BUF 帧渲染失败；该模式不回退内存回传")?;
            BgraImage::new(
                pixels,
                request.output_size.width,
                request.output_size.height,
            )
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn render_vulkan_video_frame(
    tone_mapper: &mut Option<LibplaceboToneMapper>,
    vulkan_direct_fallback: &mut HashSet<VulkanDirectFallbackKey>,
    vulkan: VulkanVideoFrame,
    source_size: RenderSize,
    output_size: RenderSize,
    frame_pts: Option<FramePts>,
    timing: &mut RenderTiming,
) -> Result<BgraImage> {
    let fallback_key = VulkanDirectFallbackKey::new(&vulkan);
    if !vulkan.source.allows_download_fallback() || !vulkan_direct_fallback.contains(&fallback_key)
    {
        let direct_result = (|| {
            if tone_mapper
                .as_ref()
                .is_none_or(|mapper| !mapper.matches_vulkan_decode_device(&vulkan.device))
            {
                *tone_mapper = Some(LibplaceboToneMapper::new_for_vulkan_decode(
                    vulkan.device.clone(),
                )?);
            }
            tone_mapper
                .as_mut()
                .expect("tone mapper initialized")
                .tone_map_vulkan_to_bgra8(&vulkan, source_size, output_size, timing)
        })();

        match direct_result {
            Ok(pixels) => {
                return BgraImage::new(pixels, output_size.width, output_size.height);
            }
            Err(error) => {
                if !vulkan.source.allows_download_fallback() {
                    return Err(error)
                        .context("VA-API/Vulkan GPU 映射帧渲染失败；该模式不回退内存回传");
                }
                tracing::warn!(
                    %error,
                    format = ?vulkan.format,
                    device = vulkan.device.key(),
                    "Vulkan direct video render failed; using software-download fallback"
                );
                vulkan_direct_fallback.insert(fallback_key);
                *tone_mapper = None;
            }
        }
    }

    render_vulkan_download_fallback(tone_mapper, &vulkan, source_size, output_size, timing)
        .with_context(|| match frame_pts {
            Some(pts) => format!("Vulkan 视频帧降级渲染失败（PTS {}ns）", pts.nsecs),
            None => "Vulkan 视频帧降级渲染失败".to_string(),
        })
}

#[cfg(not(target_os = "macos"))]
fn render_vulkan_download_fallback(
    tone_mapper: &mut Option<LibplaceboToneMapper>,
    vulkan: &VulkanVideoFrame,
    source_size: RenderSize,
    output_size: RenderSize,
    timing: &mut RenderTiming,
) -> Result<BgraImage> {
    timing.enter(Stage::Input);
    let raw = download_vulkan_frame_to_raw(vulkan, source_size)?;
    if tone_mapper.is_none() {
        *tone_mapper = Some(LibplaceboToneMapper::new()?);
    }
    let pixels = tone_mapper
        .as_mut()
        .expect("tone mapper initialized")
        .tone_map_to_bgra8(&raw, source_size, output_size, timing)?;
    BgraImage::new(pixels, output_size.width, output_size.height)
}

#[cfg(not(target_os = "macos"))]
fn download_vulkan_frame_to_raw(
    vulkan: &VulkanVideoFrame,
    size: RenderSize,
) -> Result<RawVideoFrame> {
    let mut software_frame = SoftwareFrame::new()?;
    let result = unsafe {
        ffi::av_hwframe_transfer_data(software_frame.as_mut_ptr(), vulkan.frame.as_ptr(), 0)
    };
    if result < 0 {
        return Err(anyhow!(
            "FFmpeg 下载 Vulkan 视频帧失败：{}",
            ffmpeg_error(result)
        ));
    }
    unsafe {
        let _ = ffi::av_frame_copy_props(software_frame.as_mut_ptr(), vulkan.frame.as_ptr());
    }

    Ok(RawVideoFrame {
        format: vulkan.format,
        color: vulkan.color,
        range: vulkan.range,
        chroma_site: vulkan.chroma_site,
        metadata: vulkan.metadata.clone(),
        planes: RawVideoPlanes::Owned(copy_raw_video_planes(
            software_frame.as_ptr(),
            vulkan.format,
            size,
        )?),
    })
}

#[cfg(not(target_os = "macos"))]
fn copy_raw_video_planes(
    frame: *const ffi::AVFrame,
    format: RawVideoFormat,
    size: RenderSize,
) -> Result<Vec<RawVideoPlane>> {
    let mut planes = Vec::with_capacity(format.plane_count());
    for plane_index in 0..format.plane_count() {
        let layout = format.plane_layout(size, plane_index)?;
        let data = unsafe { (*frame).data[plane_index] };
        if data.is_null() {
            return Err(anyhow!("FFmpeg raw 视频帧缺少平面数据"));
        }
        let stride = unsafe { (*frame).linesize[plane_index] };
        if stride <= 0 {
            return Err(anyhow!("FFmpeg raw 视频帧 stride 无效"));
        }
        let stride =
            usize::try_from(stride).map_err(|_| anyhow!("FFmpeg raw 视频帧 stride 无效"))?;
        if stride < layout.row_len {
            return Err(anyhow!("FFmpeg raw 视频帧 stride 小于行宽"));
        }
        let height = usize::try_from(layout.height).map_err(|_| anyhow!("视频帧过高"))?;
        let len = layout
            .row_len
            .checked_mul(height)
            .ok_or_else(|| anyhow!("视频帧平面过大"))?;
        let mut bytes = Vec::with_capacity(len);
        for row in 0..height {
            let row_start = row
                .checked_mul(stride)
                .ok_or_else(|| anyhow!("视频帧平面过大"))?;
            let row_data = unsafe { slice::from_raw_parts(data.add(row_start), layout.row_len) };
            bytes.extend_from_slice(row_data);
        }
        planes.push(RawVideoPlane {
            data: PooledBytes::from_vec(bytes),
            stride: layout.row_len,
        });
    }
    Ok(planes)
}

#[cfg(not(target_os = "macos"))]
struct SoftwareFrame {
    ptr: *mut ffi::AVFrame,
}

#[cfg(not(target_os = "macos"))]
impl SoftwareFrame {
    fn new() -> Result<Self> {
        let ptr = unsafe { ffi::av_frame_alloc() };
        if ptr.is_null() {
            return Err(anyhow!("FFmpeg 分配 Vulkan 降级 frame 失败"));
        }
        Ok(Self { ptr })
    }

    fn as_ptr(&self) -> *const ffi::AVFrame {
        self.ptr
    }

    fn as_mut_ptr(&mut self) -> *mut ffi::AVFrame {
        self.ptr
    }
}

#[cfg(not(target_os = "macos"))]
impl Drop for SoftwareFrame {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::av_frame_free(&mut self.ptr) };
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn ffmpeg_error(result: c_int) -> String {
    let mut buffer = [0; 128];
    let status = unsafe { ffi::av_strerror(result, buffer.as_mut_ptr(), buffer.len()) };
    if status < 0 {
        return format!("FFmpeg error {result}");
    }
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn duration_to_nsecs(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_presenter_joins_in_flight_render_without_holding_slot_lock() {
        let mut presenter = presenter_with_manual_render_worker(VideoOutputQueue::default());
        let state = Arc::clone(&presenter.render_worker.state);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        presenter.render_worker.results = result_rx;
        presenter.render_worker.handle = Some(thread::spawn(move || {
            assert!(matches!(
                state.take_work(false),
                Some(VideoRenderWork::Render(_))
            ));
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            state.finish_render(Duration::ZERO, None, "BGRA", None);
            result_tx
                .send(VideoRenderResult {
                    generation: 1,
                    pts: None,
                    frame: Err("test render finished".into()),
                })
                .unwrap();
            assert!(state.take_work(false).is_none());
        }));
        presenter
            .render_worker
            .enqueue_render(test_render_request(1));
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let (dropped_tx, dropped_rx) = mpsc::channel();
        thread::spawn(move || {
            drop(presenter);
            dropped_tx.send(()).unwrap();
        });
        let premature = dropped_rx.recv_timeout(Duration::from_millis(20));
        release_tx.send(()).unwrap();
        assert!(matches!(premature, Err(mpsc::RecvTimeoutError::Timeout)));
        dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("render completion must acquire the slot lock before join returns");
    }

    #[test]
    fn bgra_render_transfers_source_pixels_without_copy_or_output_resize() {
        let pixels = vec![1, 2, 3, 128, 5, 6, 7, 255];
        let allocation = pixels.as_ptr();
        let mut request = test_render_request(1);
        request.frame.pixels = FramePixels::Bgra8(pixels.into());
        request.output_size = RenderSize {
            width: 1,
            height: 1,
        };
        #[cfg(target_os = "macos")]
        let output = macos::Renderer::default().render(request).1.unwrap();
        #[cfg(not(target_os = "macos"))]
        let output = render_video_frame(
            &mut None,
            &mut HashSet::new(),
            request,
            &mut RenderTiming::default(),
        )
        .unwrap()
        .frame;
        let image = match output {
            #[cfg(target_os = "macos")]
            PresentedFrame::CoreVideo(_) => panic!("unexpected CoreVideo output"),
            PresentedFrame::Bgra(image) => image,
            #[cfg(target_os = "linux")]
            PresentedFrame::DmaBuf(_) => panic!("unexpected GPU output"),
            #[cfg(target_os = "windows")]
            PresentedFrame::Win32(_) => panic!("unexpected GPU output"),
        };
        assert_eq!(
            image.size(),
            RenderSize {
                width: 2,
                height: 1
            }
        );
        assert_eq!(image.bytes(), [1, 2, 3, 128, 5, 6, 7, 255]);
        let pixels = image.into_bytes();
        assert_eq!(pixels.as_ptr(), allocation);
    }

    fn test_render_request(generation: u64) -> VideoRenderRequest {
        VideoRenderRequest {
            destination: VideoDestination::default(),
            generation,
            frame: DecodedFrame {
                size: RenderSize {
                    width: 2,
                    height: 1,
                },
                pts: Some(FramePts { nsecs: generation }),
                key_frame: generation == 1,
                pixels: FramePixels::Bgra8(vec![0; 8].into()),
            },
            output_size: RenderSize {
                width: 2,
                height: 1,
            },
        }
    }

    fn render_state(rendering: bool) -> VideoRenderState {
        let state = VideoRenderState {
            slot: Mutex::new(VideoRenderSlot::default()),
            ready: Condvar::new(),
        };
        state.slot.lock().expect("test slot").rendering = rendering;
        state
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shader_warmup_does_not_publish_or_block_frame_admission() {
        let state = render_state(false);
        let size = RenderSize {
            width: 63,
            height: 63,
        };
        state.slot.lock().unwrap().shader_prewarm = Some(size);
        assert!(
            matches!(state.take_work(false), Some(VideoRenderWork::WarmShaders(s)) if s == size)
        );
        assert_eq!(state.snapshot().ready_results, 0);
        assert_eq!(
            state.enqueue_render(test_render_request(8)),
            VideoRenderEnqueueResult::Queued
        );
        assert_eq!(take_render_generation(&state), 8);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn actual_render_or_discard_supersedes_pending_shader_prewarm() {
        let mut presenter = presenter_with_manual_render_worker(VideoOutputQueue::default());
        let size = RenderSize {
            width: 63,
            height: 63,
        };
        let state = presenter.render_worker.state.clone();
        state.slot.lock().unwrap().shader_prewarm = Some(size);
        presenter.discard_pending_frames();
        assert!(state.slot.lock().unwrap().shader_prewarm.is_none());
        state.slot.lock().unwrap().shader_prewarm = Some(size);
        assert_eq!(
            state.enqueue_render(test_render_request(17)),
            VideoRenderEnqueueResult::Queued
        );
        assert_eq!(take_render_generation(&state), 17);
        assert!(state.slot.lock().unwrap().shader_prewarm.is_none());
    }

    fn take_render_generation(state: &VideoRenderState) -> u64 {
        match state.take_work(false) {
            Some(VideoRenderWork::Render(request)) => request.generation,
            Some(_) => panic!("unexpected non-render work"),
            None => panic!("expected render work"),
        }
    }

    fn presenter_with_manual_render_worker(vo_queue: VideoOutputQueue) -> VideoPresenter {
        let (_result_tx, result_rx) = mpsc::channel();
        let (last_seen_session_id, last_seen_presentation_generation) =
            vo_queue.presentation_identity();
        VideoPresenter {
            wakeup: None,
            vo_queue,
            render_worker: VideoRenderWorker {
                state: Arc::new(VideoRenderState {
                    slot: Mutex::new(VideoRenderSlot::default()),
                    ready: Condvar::new(),
                }),
                results: result_rx,
                handle: None,
            },
            last_seen_session_id,
            last_seen_presentation_generation,
            latest_generation: 0,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn stale_gpu_results_release_their_lease_without_recording_presentation() {
        #[cfg(target_os = "linux")]
        use crate::{
            DmaBufFrame as Frame, DmaBufTarget as NativeTarget, PresentedFrame::DmaBuf as Shared,
        };
        #[cfg(target_os = "windows")]
        use crate::{
            PresentedFrame::Win32 as Shared, Win32Frame as Frame, Win32Target as NativeTarget,
        };

        struct Target;
        #[cfg(target_os = "windows")]
        // SAFETY: the fake contains no GPU resources or external handles.
        unsafe impl crate::Win32Target for Target {
            fn last_signal(&self) -> Result<u64> {
                unreachable!()
            }

            unsafe fn publish(&mut self, _: u64) -> Result<()> {
                unreachable!()
            }
        }

        #[cfg(target_os = "linux")]
        // SAFETY: the fake contains no GPU resources or external handles.
        unsafe impl crate::DmaBufTarget for Target {
            fn release(&mut self, _: u64) -> Result<()> {
                unreachable!()
            }
            fn acquire(&mut self, _: u64) -> Result<()> {
                unreachable!()
            }
        }

        let queue = VideoOutputQueue::default();
        queue.begin_session(PlaybackSessionId(1));
        let mut presenter = presenter_with_manual_render_worker(queue.clone());
        let (tx, rx) = mpsc::channel();
        presenter.render_worker.results = rx;
        let mut target: Arc<dyn NativeTarget> = Arc::new(Target);
        for generation in [u64::MAX, presenter.latest_generation] {
            let frame = Frame {
                target: target.clone(),
                #[cfg(target_os = "linux")]
                size: RenderSize {
                    width: 4,
                    height: 4,
                },
                epoch: 7,
                imported: true,
            };
            presenter.render_worker.state.record_ready_result();
            tx.send(VideoRenderResult {
                generation,
                pts: Some(FramePts { nsecs: 9 }),
                frame: Ok(Shared(frame)),
            })
            .unwrap();
            assert!(Arc::get_mut(&mut target).is_none());
            assert!(
                presenter
                    .render_if_needed(RenderSize {
                        width: 4,
                        height: 4
                    })
                    .unwrap()
                    .is_none()
            );
            assert!(Arc::get_mut(&mut target).is_some());
            assert!(queue.snapshot().last_presentation.is_none());
        }
    }

    #[test]
    fn presenter_counts_completed_bgra_bytes_without_counting_failed_attempts() {
        let state = render_state(true);
        let frame = PresentedFrame::Bgra(BgraImage::new(vec![0; 8], 2, 1).unwrap());
        state.finish_render(Duration::ZERO, None, "CPU YUV", Some(&frame));
        state.finish_render(Duration::ZERO, None, "Vulkan", None);
        assert_eq!(
            state.snapshot().output,
            VideoOutputStats {
                last_input: Some("CPU YUV"),
                last_output: Some("CPU BGRA"),
                #[cfg(target_os = "macos")]
                last_signal: Some("SDR"),
                bgra_frames: 1,
                bgra_bytes: 8,
                ..Default::default()
            }
        );
    }

    #[test]
    fn auto_render_failure_requests_backend_fallback_while_forced_mode_returns_the_error() {
        for automatic in [false, true] {
            let queue = VideoOutputQueue::default();
            let session = PlaybackSessionId(1);
            queue.begin_session(session);
            queue.set_auto_hardware_fallback(session, automatic);
            let mut presenter = presenter_with_manual_render_worker(queue.clone());
            let (tx, rx) = mpsc::channel();
            presenter.render_worker.results = rx;
            tx.send(VideoRenderResult {
                generation: presenter.latest_generation,
                frame: Err(if cfg!(target_os = "macos") {
                    "VideoToolbox 420f import failed".into()
                } else {
                    "VA-API/Vulkan import failed".into()
                }),
                pts: None,
            })
            .unwrap();
            let result = presenter.render_if_needed(RenderSize {
                width: 2,
                height: 1,
            });
            if automatic {
                assert!(result.unwrap().is_none());
                assert!(
                    queue
                        .take_hardware_render_error(session)
                        .unwrap()
                        .contains("import failed")
                );
            } else {
                assert!(result.is_err());
                assert!(queue.take_hardware_render_error(session).is_none());
            }
        }
    }

    #[test]
    fn completed_frame_cannot_be_superseded_before_delivery() {
        let state = render_state(true);
        state.finish_render(Duration::ZERO, None, "Vulkan", None);
        assert!(!state.snapshot().rendering);
        assert_eq!(state.snapshot().ready_results, 1);
        assert!(!state.can_accept_render());
        assert_eq!(
            state.enqueue_render(test_render_request(2)),
            VideoRenderEnqueueResult::WouldBlock
        );
        state.consume_ready_result();
        assert!(state.can_accept_render());
        assert_eq!(
            state.enqueue_render(test_render_request(2)),
            VideoRenderEnqueueResult::Queued
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn initial_import_allows_one_more_frame_only_with_a_spare_slot() {
        let state = render_state(true);
        state.defer_render(true);
        assert!(state.can_accept_render());
        assert_eq!(
            state.enqueue_render(test_render_request(2)),
            VideoRenderEnqueueResult::Queued
        );
        assert_eq!(take_render_generation(&state), 2);
        state.defer_render(false);
        assert_eq!(state.snapshot().pending_requests, 2);
        assert!(!state.can_accept_render());
        state.finish_render(Duration::ZERO, None, "DRM PRIME", None);
        assert_eq!(state.snapshot().ready_results, 1);
        assert_eq!(state.snapshot().pending_requests, 1);
        assert!(!state.can_accept_render());
        state.consume_ready_result();
        assert!(!state.can_accept_render());
        assert!(matches!(
            state.take_work(false),
            Some(VideoRenderWork::PollImports)
        ));
        state.finish_render(Duration::ZERO, None, "DRM PRIME", None);
        state.consume_ready_result();
        assert!(state.can_accept_render());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn discard_cancels_pending_imports_before_starting_the_next_request() {
        let mut presenter = presenter_with_manual_render_worker(VideoOutputQueue::default());
        let state = presenter.render_worker.state.clone();
        state.defer_render(true);
        presenter.discard_pending_frames();
        assert_eq!(
            state.enqueue_render(test_render_request(2)),
            VideoRenderEnqueueResult::Queued
        );
        assert!(matches!(
            state.take_work(false),
            Some(VideoRenderWork::DiscardImports)
        ));
        assert_eq!(take_render_generation(&state), 2);
        assert_eq!(state.snapshot().pending_requests, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retirement_runs_when_idle_without_stalling_render_or_output_delivery() {
        let state = render_state(false);
        assert!(matches!(
            state.take_work(true),
            Some(VideoRenderWork::PollRetirements)
        ));
        assert!(state.can_accept_render());
        assert_eq!(
            state.enqueue_render(test_render_request(2)),
            VideoRenderEnqueueResult::Queued
        );
        assert!(matches!(
            state.take_work(true),
            Some(VideoRenderWork::Render(_))
        ));
        state.defer_render(false);
        assert!(matches!(
            state.take_work(true),
            Some(VideoRenderWork::PollImports)
        ));
        state.finish_render(Duration::ZERO, None, "DRM PRIME", None);
        assert!(matches!(
            state.take_work(true),
            Some(VideoRenderWork::PollRetirements)
        ));
        assert_eq!(state.snapshot().ready_results, 1);
        state.slot.lock().unwrap().shutdown = true;
        assert!(state.take_work(true).is_none());
    }

    #[test]
    fn video_render_queue_returns_would_block_when_rendering() {
        let state = render_state(true);

        assert_eq!(
            state.enqueue_render(test_render_request(1)),
            VideoRenderEnqueueResult::WouldBlock
        );
        assert_eq!(state.snapshot().pending_requests, 0);
    }

    #[test]
    fn video_render_queue_returns_would_block_when_request_pending() {
        let state = render_state(false);

        assert_eq!(
            state.enqueue_render(test_render_request(1)),
            VideoRenderEnqueueResult::Queued
        );
        assert_eq!(
            state.enqueue_render(test_render_request(2)),
            VideoRenderEnqueueResult::WouldBlock
        );
        assert_eq!(state.snapshot().pending_requests, 1);
        assert_eq!(take_render_generation(&state), 1);
    }

    #[test]
    fn presentation_feedback_advances_only_when_a_rendered_frame_reaches_the_ui() {
        let vo_queue = VideoOutputQueue::default();
        let session = PlaybackSessionId(1);
        vo_queue.begin_session(session);
        let mut presenter = presenter_with_manual_render_worker(vo_queue.clone());
        let (result_tx, result_rx) = mpsc::channel();
        presenter.render_worker.results = result_rx;
        let size = RenderSize {
            width: 2,
            height: 1,
        };
        assert!(vo_queue.push(session, test_render_request(1).frame));
        assert!(presenter.render_if_needed(size).unwrap().is_none());
        assert_eq!(vo_queue.snapshot().last_presentation, None);
        presenter.render_worker.state.record_ready_result();
        result_tx
            .send(VideoRenderResult {
                generation: presenter.latest_generation,
                pts: Some(FramePts {
                    nsecs: 1_000_000_000,
                }),
                frame: Ok(PresentedFrame::Bgra(
                    BgraImage::new(vec![0; 8], 2, 1).unwrap(),
                )),
            })
            .unwrap();
        assert!(presenter.render_if_needed(size).unwrap().is_some());
        let feedback = vo_queue.snapshot().last_presentation.unwrap();
        assert_eq!(feedback.timeline_nsecs, 1_000_000_000);
        assert!(presenter.render_if_needed(size).unwrap().is_none());
        assert_eq!(vo_queue.snapshot().last_presentation, Some(feedback));
    }

    #[test]
    fn presenter_wakes_after_enqueue_and_result_publication_across_sessions() {
        let queue = VideoOutputQueue::default();
        let mut presenter = VideoPresenter::new(VideoOutput::new(queue.clone())).unwrap();
        let (tx, rx) = mpsc::channel();
        let observed = queue.clone();
        presenter.set_wakeup(move || {
            // Reading the queue from a callback must not deadlock.
            tx.send(observed.snapshot().queued_frames).unwrap();
        });
        for id in 1..=2 {
            let session = PlaybackSessionId(id);
            queue.begin_session(session);
            assert!(!queue.push(PlaybackSessionId(0), test_render_request(1).frame));
            let request = test_render_request(id);
            assert!(queue.push(session, request.frame));
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
            let first = presenter.render_if_needed(request.output_size).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
            let ready = first.or_else(|| presenter.render_if_needed(request.output_size).unwrap());
            assert!(ready.is_some());
            queue.clear();
        }
        drop(presenter);
        assert!(queue.push(PlaybackSessionId::default(), test_render_request(3).frame));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn video_presenter_leaves_vo_queue_intact_while_render_worker_is_busy() {
        let vo_queue = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(1);
        vo_queue.begin_session(session_id);
        assert!(vo_queue.push(session_id, test_render_request(1).frame));
        assert!(vo_queue.push(session_id, test_render_request(2).frame));
        let mut presenter = presenter_with_manual_render_worker(vo_queue.clone());
        presenter
            .render_worker
            .state
            .slot
            .lock()
            .expect("test slot")
            .rendering = true;

        let rendered = presenter
            .render_if_needed(RenderSize {
                width: 2,
                height: 1,
            })
            .expect("render_if_needed succeeds");

        assert!(rendered.is_none());
        assert_eq!(vo_queue.snapshot().queued_frames, 2);
        assert_eq!(presenter.render_worker.snapshot().pending_requests, 0);
    }

    #[test]
    fn video_presenter_discards_render_backlog_after_vo_queue_session_change() {
        let vo_queue = VideoOutputQueue::default();
        vo_queue.begin_session(PlaybackSessionId(1));
        let mut presenter = presenter_with_manual_render_worker(vo_queue.clone());

        assert_eq!(
            presenter
                .render_worker
                .enqueue_render(test_render_request(1)),
            VideoRenderEnqueueResult::Queued
        );
        assert_eq!(presenter.render_worker.snapshot().pending_requests, 1);

        vo_queue.begin_session(PlaybackSessionId(2));
        presenter.sync_vo_queue_session();

        assert_eq!(presenter.last_seen_session_id, PlaybackSessionId(2));
        assert_eq!(presenter.latest_generation, 1);
        assert_eq!(presenter.render_worker.snapshot().pending_requests, 0);
    }

    #[test]
    fn video_presenter_invalidates_in_flight_generation_after_recovery_discard() {
        let vo_queue = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(3);
        vo_queue.begin_session(session_id);
        let mut presenter = presenter_with_manual_render_worker(vo_queue.clone());

        assert_eq!(
            presenter
                .render_worker
                .enqueue_render(test_render_request(presenter.latest_generation)),
            VideoRenderEnqueueResult::Queued
        );
        assert_eq!(presenter.render_worker.snapshot().pending_requests, 1);

        let (_, previous_presentation_generation) = vo_queue.presentation_identity();
        assert_eq!(vo_queue.discard_pending_frames(session_id), 0);
        presenter.sync_vo_queue_session();

        assert_eq!(presenter.last_seen_session_id, session_id);
        assert_eq!(
            presenter.last_seen_presentation_generation,
            previous_presentation_generation.wrapping_add(1)
        );
        assert_eq!(presenter.latest_generation, 1);
        assert_eq!(presenter.render_worker.snapshot().pending_requests, 0);
    }

    #[test]
    fn recovery_discard_rejects_completed_old_render_result() {
        let vo_queue = VideoOutputQueue::default();
        let session_id = PlaybackSessionId(4);
        vo_queue.begin_session(session_id);
        let (result_tx, result_rx) = mpsc::channel();
        let (last_seen_session_id, last_seen_presentation_generation) =
            vo_queue.presentation_identity();
        let render_state = Arc::new(VideoRenderState {
            slot: Mutex::new(VideoRenderSlot::default()),
            ready: Condvar::new(),
        });
        let mut presenter = VideoPresenter {
            wakeup: None,
            vo_queue: vo_queue.clone(),
            render_worker: VideoRenderWorker {
                state: render_state.clone(),
                results: result_rx,
                handle: None,
            },
            last_seen_session_id,
            last_seen_presentation_generation,
            latest_generation: 0,
        };

        assert_eq!(vo_queue.discard_pending_frames(session_id), 0);
        presenter.sync_vo_queue_session();
        render_state.record_ready_result();
        result_tx
            .send(VideoRenderResult {
                generation: 0,
                pts: None,
                frame: Err("stale hardware render must be ignored".to_string()),
            })
            .expect("test result receiver");

        assert!(
            presenter
                .render_worker
                .take_ready_frame(presenter.latest_generation)
                .expect("stale result is ignored")
                .is_none()
        );
        assert_eq!(render_state.snapshot().ready_results, 0);
    }

    #[test]
    fn video_presenter_snapshot_reports_render_worker_block() {
        let snapshot = video_presenter_snapshot(
            VideoOutputQueueSnapshot {
                active_session_id: PlaybackSessionId(1),
                last_presentation: None,
                queued_frames: 1,
                queue_capacity: 3,
                dropped_frames: 0,
                render_backpressure: RenderBackpressure {
                    rendering: true,
                    pending_requests: 1,
                    last_render_nsecs: 55_000_000,
                    average_render_nsecs: 40_000_000,
                },
            },
            VideoRenderWorkerSnapshot {
                output: VideoOutputStats::default(),
                rendering: true,
                pending_requests: 1,
                ready_results: 0,
                last_render_nsecs: 55_000_000,
                average_render_nsecs: 40_000_000,
            },
        );

        assert_eq!(snapshot.queued, 1);
        assert!(snapshot.rendering);
        assert!(!snapshot.ready);
        assert_eq!(snapshot.last_render_ms, 55.0);
        assert_eq!(snapshot.blocked_on, Some("render_worker"));
    }

    #[test]
    fn video_presenter_snapshot_reports_vo_queue_block() {
        let snapshot = video_presenter_snapshot(
            VideoOutputQueueSnapshot {
                active_session_id: PlaybackSessionId(1),
                last_presentation: None,
                queued_frames: 3,
                queue_capacity: 3,
                dropped_frames: 2,
                render_backpressure: RenderBackpressure::default(),
            },
            VideoRenderWorkerSnapshot {
                ready_results: 1,
                ..VideoRenderWorkerSnapshot::default()
            },
        );

        assert_eq!(snapshot.queued, 3);
        assert!(snapshot.ready);
        assert_eq!(snapshot.dropped_frames, 2);
        assert_eq!(snapshot.blocked_on, Some("vo_queue"));
    }
}
