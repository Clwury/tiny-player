//! Worker wall time and libplacebo's asynchronous GPU samples have different clocks.
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use super::{FrameColor, RenderSize, ffi};

mod gpu;

const WINDOW: u32 = 30;
const GPU_SAMPLE_INTERVAL: u64 = 15;

static DELAYED_PEAK: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("TINY_PLAYER_DELAYED_PEAK").is_none_or(|v| v != "0"));

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Scaling {
    #[default]
    Quality,
    #[cfg(target_os = "linux")]
    Balanced,
    #[cfg(target_os = "linux")]
    Performance,
}

fn render_params(scaling: Scaling) -> ffi::pl_render_params {
    let mut params = unsafe { ffi::pl_render_default_params };
    if scaling != Scaling::Quality {
        params.plane_upscaler = &raw const ffi::pl_filter_bilinear;
    }
    #[cfg(target_os = "linux")]
    if scaling == Scaling::Performance {
        // Use the texture sampler for minification. Keep color, Dolby Vision,
        // peak detection and the main image upscaler on the normal path.
        params.downscaler = std::ptr::null();
    }
    params
}

// Both HDR10 and decoded Dolby Vision use PQ. Preserve the pinned renderer
// preset (including a disabled detector) and never mutate libplacebo's globals.
fn delayed_peak(
    transfer: ffi::pl_color_transfer,
    enabled: bool,
) -> Option<ffi::pl_peak_detect_params> {
    if !enabled || transfer != ffi::pl_color_transfer_PL_COLOR_TRC_PQ {
        return None;
    }
    // SAFETY: the preset and its optional detector have static storage.
    let mut params = unsafe { *ffi::pl_render_default_params.peak_detect_params.as_ref()? };
    params.allow_delayed = true;
    Some(params)
}

fn has_dovi_level1(source: &ffi::pl_frame) -> bool {
    source.repr.sys == ffi::pl_color_system_PL_COLOR_SYSTEM_DOLBYVISION
        && !source.repr.dovi.is_null()
        && source.color.hdr.max_pq_y > 0.0
        && source.color.hdr.avg_pq_y > 0.0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Stage {
    #[default]
    Other,
    PoolPrepare,
    SlotNew,
    SlotBegin,
    Input,
    DoviPrepare,
    RenderImage,
    InputRelease,
    TexPoll,
    VulkanHold,
    OutputImport,
    OutputAcquire,
    Readback,
    Bgra,
}

const STAGES: usize = Stage::Bgra as usize + 1;

#[derive(Default)]
pub(crate) struct RenderTiming {
    since: Option<Instant>,
    stage: Stage,
    elapsed: [Duration; STAGES],
    import_idle: Duration,
    input_queue_depth: usize,
    input_queue_wait: bool,
    per_frame: bool,
    sample_gpu: bool,
    pub(super) measure_gpu: bool,
    pub(super) gpu_time: Option<Duration>,
    delayed_peak: bool,
    dovi_level1: bool,
    scaling: Scaling,
    passes: Vec<gpu::Pass>,
}

impl RenderTiming {
    pub(crate) fn new(start: Instant, frame_number: u64) -> Self {
        let enabled = tracing::event_enabled!(tracing::Level::DEBUG);
        let per_frame = enabled && tracing::event_enabled!(tracing::Level::TRACE);
        Self {
            since: enabled.then_some(start),
            per_frame,
            sample_gpu: enabled
                && (per_frame
                    || frame_number == 1
                    || frame_number.is_multiple_of(GPU_SAMPLE_INTERVAL)),
            ..Self::default()
        }
    }

    // A switch ends the previous interval, including nested work like
    // Dolby Vision preparation and per-plane waits. No overlapping totals.
    pub(crate) fn enter(&mut self, next: Stage) {
        if self.since.is_some() {
            self.switch(next, Instant::now());
        }
    }

    // A different frame can render between two polls. Exclude that interval
    // from both the worker's total and its individual stage costs.
    #[cfg(target_os = "linux")]
    pub(crate) fn exclude_idle(&mut self, elapsed: Duration) {
        if let Some(since) = &mut self.since {
            *since += elapsed;
        }
        self.import_idle += elapsed;
    }

    pub(crate) fn active_duration(&self, start: Instant, end: Instant) -> Duration {
        end.duration_since(start).saturating_sub(self.import_idle)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn record_input_queue(&mut self, depth: usize, wait: bool) {
        self.input_queue_depth = depth;
        self.input_queue_wait = wait;
    }

    pub(super) fn previous_input_busy(&self) -> bool {
        self.input_queue_depth > 1
    }

    fn switch(&mut self, next: Stage, now: Instant) {
        if let Some(since) = self.since.replace(now) {
            self.elapsed[self.stage as usize] += now.duration_since(since);
        }
        self.stage = next;
    }

    pub(super) unsafe fn render_image(
        &mut self,
        renderer: ffi::pl_renderer,
        source: &ffi::pl_frame,
        target: &ffi::pl_frame,
        scaling: Scaling,
    ) -> bool {
        self.enter(Stage::RenderImage);
        self.scaling = scaling;
        let mut params = render_params(scaling);
        // libplacebo prefers supplied CIE Y values for tone mapping. A
        // detector would still scan every pixel to fill already-set fields.
        self.dovi_level1 = has_dovi_level1(source);
        let peak = delayed_peak(source.color.transfer, !self.dovi_level1 && *DELAYED_PEAK);
        self.delayed_peak = peak.is_some();
        if self.dovi_level1 {
            params.peak_detect_params = std::ptr::null();
        } else if let Some(peak) = peak.as_ref() {
            params.peak_detect_params = peak;
        }
        let mut capture = gpu::Capture {
            since: Instant::now(),
            passes: self.sample_gpu.then_some(&mut self.passes),
            total: Some(Duration::ZERO),
        };
        if self.sample_gpu || self.measure_gpu {
            params.info_callback = Some(gpu::collect);
            params.info_priv = std::ptr::from_mut(&mut capture).cast();
        }
        // libplacebo consumes the detector and invokes the callback synchronously.
        // Both stack allocations stay alive until pl_render_image returns.
        let result = unsafe { ffi::pl_render_image(renderer, source, target, &params) };
        self.gpu_time = capture.total.filter(|t| !t.is_zero());
        self.enter(Stage::Other);
        result
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Path {
    pub source: RenderSize,
    pub size: RenderSize,
    pub input: &'static str,
    pub color: Option<FrameColor>,
    pub output: &'static str,
}

#[derive(Default)]
pub(crate) struct RenderStats {
    path: Option<Path>,
    delayed_peak: bool,
    dovi_level1: bool,
    scaling: Scaling,
    frames: u32,
    last_pts_ns: Option<u64>,
    sums: [Duration; STAGES],
    max: Duration,
    import_idle: Duration,
    input_queue_max: usize,
    input_queue_busy: u32,
    input_queue_waits: u32,
}

impl RenderStats {
    // Called after handing off the result, outside both the worker lock
    // and the time used for deciding whether to drop video frames.
    pub(crate) fn record(
        &mut self,
        mut timing: RenderTiming,
        end: Instant,
        path: Path,
        pts_ns: Option<u64>,
    ) {
        if timing.since.is_none() {
            *self = Self::default();
            return;
        }
        timing.switch(Stage::Other, end);
        let cold = timing.elapsed[Stage::SlotNew as usize] > Duration::ZERO;
        let single = cold || path.output == "failed" || timing.per_frame;
        if self.path != Some(path)
            || self.delayed_peak != timing.delayed_peak
            || self.dovi_level1 != timing.dovi_level1
            || self.scaling != timing.scaling
            || single
        {
            self.flush();
        }
        self.path = Some(path);
        self.delayed_peak = timing.delayed_peak;
        self.dovi_level1 = timing.dovi_level1;
        self.scaling = timing.scaling;
        self.last_pts_ns = pts_ns;
        self.frames += 1;
        self.import_idle += timing.import_idle;
        self.input_queue_max = self.input_queue_max.max(timing.input_queue_depth);
        self.input_queue_busy += u32::from(timing.previous_input_busy());
        self.input_queue_waits += u32::from(timing.input_queue_wait);
        self.max = self.max.max(timing.elapsed.iter().sum());
        for (sum, sample) in self.sums.iter_mut().zip(timing.elapsed) {
            *sum += sample;
        }
        if single || self.frames == WINDOW {
            self.flush();
        }
        for pass in timing.passes {
            pass.log(path, pts_ns);
        }
    }

    pub(crate) fn flush(&mut self) {
        let Some(path) = self.path else { return };
        let ms = |duration: Duration| (duration / self.frames).as_nanos() as f64 / 1e6;
        let avg = |stage: Stage| ms(self.sums[stage as usize]);
        tracing::debug!(
            input = path.input, output = path.output, color = ?path.color,
            source = ?path.source, size = ?path.size,
            delayed_peak = self.delayed_peak,
            dovi_level1 = self.dovi_level1,
            scaling = ?self.scaling,
            bilinear_chroma = self.scaling != Scaling::Quality,
            frames = self.frames, last_pts_ns = ?self.last_pts_ns,
            render_total_ms = ms(self.sums.iter().sum()),
            render_max_ms = self.max.as_nanos() as f64 / 1e6,
            pool_prepare_ms = avg(Stage::PoolPrepare),
            slot_new_ms = avg(Stage::SlotNew),
            slot_begin_ms = avg(Stage::SlotBegin),
            input_prepare_ms = avg(Stage::Input),
            dovi_prepare_ms = avg(Stage::DoviPrepare),
            pl_render_image_ms = avg(Stage::RenderImage),
            input_release_ms = avg(Stage::InputRelease),
            pl_tex_poll_wait_ms = avg(Stage::TexPoll),
            input_queue_max = self.input_queue_max,
            input_queue_busy = self.input_queue_busy,
            input_queue_waits = self.input_queue_waits,
            pl_vulkan_hold_ms = avg(Stage::VulkanHold),
            output_import_ms = avg(Stage::OutputImport),
            output_import_pending_ms = ms(self.import_idle),
            output_acquire_ms = avg(Stage::OutputAcquire),
            pl_tex_download_ms = avg(Stage::Readback),
            bgra_ms = avg(Stage::Bgra),
            other_ms = avg(Stage::Other),
            "video render stage timings"
        );
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests;
