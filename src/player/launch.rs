//! The backend resets the playback log on load. Keep pre-load milestones on
//! the accepted request until then, never in a global 'last click' slot.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Entry {
    Detail,
    Queue,
    AutoNext,
}

/// Optional application milestones. No account, item or transport data.
#[derive(Clone, Copy, Debug)]
pub struct PlaybackLaunchTiming {
    entry: Entry,
    started: Instant,
    worker: Instant,
    prepared: Instant,
}

impl PlaybackLaunchTiming {
    pub(crate) fn measure<T>(
        entry: Entry,
        started: Instant,
        work: impl FnOnce() -> T,
    ) -> (T, Self) {
        let worker = Instant::now();
        let result = work();
        (
            result,
            Self {
                entry,
                started,
                worker,
                prepared: Instant::now(),
            },
        )
    }

    pub(crate) fn failed(self) {
        tracing::debug!(
            entry = ?self.entry,
            prepare_ms = ms(self.worker, self.prepared),
            elapsed_ms = ms(self.started, Instant::now()),
            "playback source preparation failed"
        );
    }
}

fn ms(start: Instant, end: Instant) -> f64 {
    end.saturating_duration_since(start).as_secs_f64() * 1000.
}

#[derive(Default)]
pub(super) struct LaunchLog {
    launch: u64,
    seek: u64,
    pending: Option<(Instant, Instant)>,
}

impl LaunchLog {
    pub(super) fn begin(
        timing: Option<PlaybackLaunchTiming>,
        opening: Instant,
        failed: bool,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let launch = NEXT.fetch_add(1, Ordering::Relaxed);
        let loaded = Instant::now();
        let start = timing.map_or(opening, |t| t.started);
        tracing::debug!(
            launch,
            entry = ?timing.map(|t| t.entry),
            before_worker_ms = ?timing.map(|t| ms(t.started, t.worker)),
            prepare_ms = ?timing.map(|t| ms(t.worker, t.prepared)),
            handoff_ms = ?timing.map(|t| ms(t.prepared, opening)),
            backend_start_ms = ms(opening, loaded),
            elapsed_ms = ms(start, loaded),
            failed,
            "playback launch timing"
        );
        Self {
            launch,
            seek: 0,
            pending: (!failed).then_some((start, loaded)),
        }
    }

    pub(super) fn seek(&mut self, started: Instant, accepted: bool) {
        self.finish("superseded");
        self.seek = self.seek.wrapping_add(1);
        self.pending = Some((started, Instant::now()));
        if !accepted {
            self.finish("rejected");
        }
    }

    pub(super) fn finish(&mut self, outcome: &'static str) {
        if let Some((started, submitted)) = self.pending.take() {
            let now = Instant::now();
            tracing::debug!(
                launch = self.launch,
                seek = self.seek,
                outcome,
                after_submit_ms = ms(submitted, now),
                elapsed_ms = ms(started, now),
                "playback launch timing"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_clones_keep_their_own_milestones_even_when_results_arrive_out_of_order() {
        let a = Instant::now();
        let b = Instant::now();
        let (_, second) = PlaybackLaunchTiming::measure(Entry::Queue, b, || ());
        let (_, first) = PlaybackLaunchTiming::measure(Entry::Detail, a, || ());
        let current = LaunchLog::begin(Some(second), Instant::now(), false);
        let stale = LaunchLog::begin(Some(first), Instant::now(), false);
        assert_ne!(current.launch, stale.launch);
        assert_eq!(current.pending.unwrap().0, b);
        assert_eq!(stale.pending.unwrap().0, a);
        assert!(second.worker <= second.prepared && second.prepared <= first.worker);
    }

    #[test]
    fn failures_and_superseded_seeks_cannot_complete_a_later_measurement() {
        let now = Instant::now();
        assert!(LaunchLog::begin(None, now, true).pending.is_none());
        let mut log = LaunchLog::begin(None, now, false);
        log.seek(now, true);
        log.seek(now, false);
        assert!(log.pending.is_none());
        let fresh = Instant::now();
        log.seek(fresh, true);
        assert_eq!(log.seek, 3);
        assert_eq!(log.pending.unwrap().0, fresh);
        log.finish("frame");
        log.finish("closed");
        assert!(log.pending.is_none());
    }
}
