//! Adapt only the Linux external renderer. Asynchronous GPU pass timings
//! indicate headroom even when the worker only spends microseconds submitting.
use std::{sync::LazyLock, time::Duration};

use super::{RenderSize, timing::Scaling};

#[derive(Clone, Copy, Default)]
pub(crate) struct Playback {
    pub resizing: bool,
    pub fullscreen: bool,
    pub drops: u64,
    pub budget: Option<Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Native,
    Fixed(Scaling),
    Legacy,
}

static MODE: LazyLock<Mode> =
    LazyLock::new(
        || match std::env::var("TINY_PLAYER_DMABUF_SCALING").as_deref() {
            Ok("native") => Mode::Native,
            Ok("quality") => Mode::Fixed(Scaling::Quality),
            Ok("balanced") => Mode::Fixed(Scaling::Balanced),
            Ok("performance") => Mode::Fixed(Scaling::Performance),
            Ok("legacy") => Mode::Legacy,
            _ => Mode::Auto,
        },
    );

#[derive(Default)]
pub(super) struct Controller {
    run: Option<Run>,
}

// Scale both axes from the requested size, never from a rounded intermediate.
// At UHD these are 2160p, 1800p, 1440p and 1080p.
const NATIVE: u32 = 6;
const MIN_SCALE: u32 = NATIVE / 2;
const TARGET_LOAD: f64 = 0.8;

struct Run {
    key: (u64, RenderSize, RenderSize),
    scaling: Scaling,
    adaptive_size: bool,
    scale_sixths: u32,
    pressure: Duration,
    drops: u64,
    new_drop: bool,
    budget: Option<Duration>,
    gpu_load: Option<f64>,
    slow: u8,
    stable: Duration,
    recovery: Duration,
}

impl Controller {
    // Size changes apply to the next frame. Keep the original viewport as
    // the key so a smaller allocation cannot trigger a new run on its own.
    pub(super) fn output_size(
        &self,
        playback: Playback,
        source: RenderSize,
        target: RenderSize,
        generation: u64,
    ) -> RenderSize {
        if playback.fullscreen
            && !playback.resizing
            && let Some(run) = &self.run
            && run.key == (generation, source, target)
        {
            return run.size();
        }
        target
    }

    pub(super) fn select(
        &mut self,
        playback: Playback,
        source: RenderSize,
        target: RenderSize,
        generation: u64,
    ) -> Scaling {
        self.select_mode(*MODE, playback, source, target, generation)
    }

    fn select_mode(
        &mut self,
        mode: Mode,
        playback: Playback,
        source: RenderSize,
        target: RenderSize,
        generation: u64,
    ) -> Scaling {
        if !playback.fullscreen || playback.resizing || !matches!(mode, Mode::Auto | Mode::Native) {
            self.run = None;
            return match mode {
                _ if !playback.resizing && !playback.fullscreen => Scaling::Quality,
                Mode::Fixed(scaling) => scaling,
                Mode::Legacy if playback.resizing => Scaling::Balanced,
                Mode::Legacy => Scaling::Quality,
                Mode::Auto | Mode::Native => Scaling::Performance,
            };
        }

        let key = (generation, source, target);
        if self.run.as_ref().is_none_or(|run| run.key != key) {
            self.run = Some(Run {
                key,
                scaling: Scaling::Performance,
                adaptive_size: mode == Mode::Auto
                    && u64::from(target.width) * u64::from(target.height) > 3200 * 1800,
                scale_sixths: NATIVE,
                pressure: Duration::ZERO,
                drops: playback.drops,
                new_drop: false,
                budget: playback.budget,
                gpu_load: None,
                slow: 0,
                stable: Duration::ZERO,
                recovery: Duration::from_millis(800),
            });
        }
        let run = self.run.as_mut().unwrap();
        run.budget = playback.budget;
        run.new_drop = playback.drops > run.drops;
        if run.new_drop {
            run.reduce("output drop");
        }
        run.drops = playback.drops;
        run.scaling
    }

    pub(super) fn measuring(&self) -> bool {
        self.run.is_some()
    }

    pub(super) fn observe(&mut self, worker: Duration, gpu: Option<Duration>, input_busy: bool) {
        let Some(run) = self.run.as_mut() else { return };
        // Startup previews and forced refreshes have no normal deadline.
        let Some(budget) = run.budget else { return };
        let worker_load = worker.div_duration_f64(budget);
        if let Some(gpu) = gpu {
            let load = gpu.div_duration_f64(budget);
            run.gpu_load = Some(run.gpu_load.map_or(load, |avg| avg * 0.8 + load * 0.2));
        }
        // Worker and GPU time overlap. Summing them would count waits twice.
        // With asynchronous retirement the worker can submit on time while
        // the compositor falls behind. A busy previous input corroborates
        // high GPU load, but short submission intervals alone do not.
        let busy =
            input_busy && gpu.is_some() && run.gpu_load.is_some_and(|load| load >= TARGET_LOAD);
        if run.downscale_if_needed(budget, worker, gpu, busy) {
            return;
        }
        if busy
            || worker_load >= 1.0
            || (gpu.is_some() && run.gpu_load.is_some_and(|load| load >= 0.95))
        {
            run.stable = Duration::ZERO;
            run.slow += 1;
            if run.slow >= 2 {
                run.reduce("frame budget");
            }
            return;
        }
        run.slow = 0;

        let (upgrade, limit) = match run.scaling {
            Scaling::Performance if run.scale_sixths < NATIVE => {
                // Reserve 20% headroom at the *next* pixel count.
                let ratio = f64::from(run.scale_sixths) / f64::from(run.scale_sixths + 1);
                (Scaling::Performance, TARGET_LOAD * ratio * ratio)
            }
            Scaling::Performance => (Scaling::Balanced, 0.67),
            Scaling::Balanced => (Scaling::Quality, 0.50),
            Scaling::Quality => return,
        };
        if gpu.is_none() || !run.gpu_load.is_some_and(|load| load < limit) || worker_load >= limit {
            run.stable = Duration::ZERO;
            return;
        }
        run.stable = run.stable.saturating_add(budget);
        if run.stable >= run.recovery {
            if run.scale_sixths < NATIVE {
                run.set_scale(run.scale_sixths + 1);
            } else {
                run.switch(upgrade, "sustained headroom", Duration::from_secs(2));
            }
        }
    }
}

impl Run {
    fn size(&self) -> RenderSize {
        let target = self.key.2;
        let scale = |value| {
            let n = u64::from(value) * u64::from(self.scale_sixths);
            ((n + u64::from(NATIVE / 2)) / u64::from(NATIVE)) as u32
        };
        RenderSize {
            width: scale(target.width),
            height: scale(target.height),
        }
    }

    fn downscale_if_needed(
        &mut self,
        budget: Duration,
        worker: Duration,
        gpu: Option<Duration>,
        busy: bool,
    ) -> bool {
        if !self.adaptive_size
            || self.scale_sixths == MIN_SCALE
            || self.scaling != Scaling::Performance
        {
            return false;
        }
        // A late allocation or isolated timestamp must not cost a size step.
        let step = budget.min(Duration::from_millis(50));
        if !busy && worker < budget && gpu.is_none_or(|duration| duration < budget) {
            self.pressure = self.pressure.saturating_sub(step);
            return false;
        }
        self.pressure += step;
        // A new output drop corroborates sustained GPU pressure. Require a
        // current timestamp so an older average can't accelerate a resize.
        let missed_load = self
            .gpu_load
            .filter(|&load| self.new_drop && gpu.is_some() && load >= 1.0);
        let threshold = Duration::from_millis(if missed_load.is_some() { 125 } else { 333 });
        if self.pressure < threshold {
            return false;
        }

        // Skip at most one intermediate allocation when even the next
        // pixel count would leave too little headroom.
        let mut next = self.scale_sixths - 1;
        let ratio = f64::from(next) / f64::from(self.scale_sixths);
        if next > MIN_SCALE && missed_load.is_some_and(|load| load * ratio * ratio > TARGET_LOAD) {
            next -= 1;
        }
        self.set_scale(next);
        true
    }

    fn set_scale(&mut self, scale_sixths: u32) {
        let previous = self.size();
        self.scale_sixths = scale_sixths;
        tracing::debug!(target = ?self.key.2, ?previous, size = ?self.size(), gpu_load = ?self.gpu_load,
            new_drop = self.new_drop, pressure_ms = self.pressure.as_millis() as u64,
            budget_ms = self.budget.map(|t| t.as_secs_f64() * 1000.0),
            "DMA-BUF fullscreen resolution changed");
        self.pressure = Duration::ZERO;
        self.gpu_load = None;
        self.slow = 0;
        self.stable = Duration::ZERO;
        self.recovery = Duration::from_secs(5);
    }

    fn reduce(&mut self, reason: &'static str) {
        let lower = match self.scaling {
            Scaling::Quality => Scaling::Balanced,
            Scaling::Balanced | Scaling::Performance => Scaling::Performance,
        };
        self.switch(lower, reason, Duration::from_secs(5));
    }

    fn switch(&mut self, scaling: Scaling, reason: &'static str, recovery: Duration) {
        if self.scaling != scaling {
            tracing::debug!(from = ?self.scaling, to = ?scaling, reason,
                budget_ms = self.budget.map(|t| t.as_secs_f64() * 1000.0), gpu_load = ?self.gpu_load,
                "DMA-BUF fullscreen scaling changed");
            self.scaling = scaling;
            self.pressure = Duration::ZERO;
            self.gpu_load = None;
        }
        self.slow = 0;
        self.stable = Duration::ZERO;
        self.recovery = recovery;
    }
}

#[cfg(test)]
mod tests;
