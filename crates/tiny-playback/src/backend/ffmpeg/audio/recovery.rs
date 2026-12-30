//! Keep CPAL teardown (which joins its worker) on the playback coordinator.
use super::{AudioOutput, AudioShared, Duration, Instant, Ordering, StreamTrait};

#[derive(Default)]
struct RetryBudget {
    attempts: u8,
    last_attempt: Option<Instant>,
}

impl RetryBudget {
    fn reset_after_success(&mut self) {
        self.attempts = 0;
        self.last_attempt = None;
    }

    fn retry_delay(&mut self, now: Instant) -> Result<Duration, String> {
        let elapsed = self.last_attempt.map(|t| now.saturating_duration_since(t));
        let minimum = match self.attempts {
            0 => Duration::ZERO,
            1 => Duration::from_millis(75),
            2 => Duration::from_millis(200),
            _ => return Err("系统音频输出连续恢复失败，请检查播放设备并重新打开视频".into()),
        };
        let delay = minimum.saturating_sub(elapsed.unwrap_or_default());
        if delay.is_zero() {
            self.attempts += 1;
            self.last_attempt = Some(now);
        }
        Ok(delay)
    }
}

pub(super) struct StreamRecovery {
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
    budget: RetryBudget,
}

impl StreamRecovery {
    pub(super) fn new(device: cpal::Device, config: cpal::SupportedStreamConfig) -> Self {
        Self {
            device,
            config,
            budget: RetryBudget::default(),
        }
    }
}

impl AudioShared {
    /// Notify the coordinator and log only once per broken stream. Ordinary
    /// underruns still use CPAL's own recovery and the existing diagnostics.
    pub(super) fn report_stream_error(&self, error: &cpal::StreamError) -> bool {
        if requires_reopen(error) {
            if self.stream_failed.swap(true, Ordering::AcqRel) {
                return false;
            }
            self.control.wake();
        }
        true
    }
}

fn requires_reopen(error: &cpal::StreamError) -> bool {
    match error {
        cpal::StreamError::DeviceNotAvailable | cpal::StreamError::StreamInvalidated => true,
        // CPAL prepares ALSA again on an ordinary xrun. POLLERR instead loops
        // without ever invoking the data callback on a disconnected stream.
        cpal::StreamError::BackendSpecific { err } => {
            err.description.contains("POLLERR")
                || err.description.contains("snd_pcm_poll_descriptors_revents")
        }
        _ => false,
    }
}

impl AudioOutput {
    /// Return true while waiting to retry. Do not clear buffered samples or
    /// replace the clock handle held by the scheduler. The existing activity
    /// watchdog still handles timeline stalls independently of driver errors.
    pub(in crate::backend::ffmpeg) fn service_stream_failure(&mut self) -> Result<bool, String> {
        if !self.shared.stream_failed.load(Ordering::Acquire) {
            return Ok(false);
        }
        let stream_active = self.stream_active();
        let Some(recovery) = self.recovery.as_mut() else {
            return Ok(false);
        };
        // Join the old callback before clearing its flag or opening another
        // consumer of the same buffer. No audio or queue lock is held here.
        drop(self._stream.take());
        let delay = recovery.budget.retry_delay(Instant::now())?;
        if !delay.is_zero() {
            let control = &self.shared.control;
            control.wait_for_wake_change(
                control.wake_generation(),
                delay.min(Duration::from_millis(20)),
            );
            return Ok(true);
        }
        self.shared.stream_failed.store(false, Ordering::Release);
        let result = Self::open_stream(&recovery.device, &recovery.config, &self.shared).and_then(
            |stream| {
                if stream_active {
                    stream
                        .play()
                        .map_err(|e| format!("重新启动系统音频输出流失败：{e}"))?;
                }
                Ok(stream)
            },
        );
        match result {
            Ok(stream) => {
                self._stream = Some(stream);
                recovery.budget.reset_after_success();
                tracing::info!("reopened native audio output after stream failure");
                Ok(false)
            }
            Err(error) => {
                self.shared.stream_failed.store(true, Ordering::Release);
                tracing::warn!(%error, "failed to reopen native audio output");
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alsa_pollerr_needs_reopen_but_recoverable_xruns_do_not() {
        let error = |description: &str| cpal::StreamError::BackendSpecific {
            err: cpal::BackendSpecificError {
                description: description.into(),
            },
        };
        assert!(requires_reopen(&error("`alsa::poll()` returned POLLERR")));
        assert!(requires_reopen(&error(
            "ALSA function 'snd_pcm_poll_descriptors_revents' failed with error 'Unknown errno (-2)'"
        )));
        assert!(requires_reopen(&cpal::StreamError::DeviceNotAvailable));
        assert!(requires_reopen(&cpal::StreamError::StreamInvalidated));
        assert!(!requires_reopen(&cpal::StreamError::BufferUnderrun));
        assert!(!requires_reopen(&error(
            "`alsa::poll()` spuriously returned"
        )));
    }

    #[test]
    fn burst_wakes_coordinator_once_and_new_stream_can_signal_again() {
        use super::super::{Arc, FfmpegControl};
        let control = Arc::new(FfmpegControl::new(
            crate::render_host::PlaybackSessionId::default(),
        ));
        let shared = AudioShared::new(4800, 48_000, 2, control.clone());
        let before = control.wake_generation();
        assert!(shared.report_stream_error(&cpal::StreamError::BufferUnderrun));
        assert_eq!(control.wake_generation(), before);
        let error = cpal::StreamError::StreamInvalidated;
        assert!(shared.report_stream_error(&error));
        for _ in 0..1000 {
            assert!(!shared.report_stream_error(&error));
        }
        assert_eq!(control.wake_generation(), before + 1);
        assert!(shared.stream_failed.swap(false, Ordering::AcqRel));
        assert!(shared.report_stream_error(&error));
        assert_eq!(control.wake_generation(), before + 2);
    }

    #[test]
    fn reopen_budget_backs_off_and_bounds_immediate_refailures() {
        let mut budget = RetryBudget::default();
        let start = Instant::now();
        let mut tick = |ms| budget.retry_delay(start + Duration::from_millis(ms));
        assert_eq!(tick(0).unwrap(), Duration::ZERO);
        assert_eq!(tick(5).unwrap(), Duration::from_millis(70));
        assert_eq!(tick(75).unwrap(), Duration::ZERO);
        assert_eq!(tick(200).unwrap(), Duration::from_millis(75));
        assert_eq!(tick(275).unwrap(), Duration::ZERO);
        assert!(tick(276).is_err());
    }

    #[test]
    fn reopen_budget_remains_bounded_after_long_failures() {
        let mut budget = RetryBudget::default();
        let start = Instant::now();
        let mut tick = |seconds| budget.retry_delay(start + Duration::from_secs(seconds));
        assert_eq!(tick(0).unwrap(), Duration::ZERO);
        assert_eq!(tick(6).unwrap(), Duration::ZERO);
        assert_eq!(tick(12).unwrap(), Duration::ZERO);
        assert!(tick(18).is_err());
    }

    #[test]
    fn reopen_budget_resets_after_success() {
        let mut budget = RetryBudget::default();
        let start = Instant::now();
        assert_eq!(
            budget
                .retry_delay(start + Duration::from_millis(0))
                .unwrap(),
            Duration::ZERO
        );
        assert_eq!(
            budget
                .retry_delay(start + Duration::from_millis(75))
                .unwrap(),
            Duration::ZERO
        );
        assert_eq!(
            budget
                .retry_delay(start + Duration::from_millis(275))
                .unwrap(),
            Duration::ZERO
        );
        assert!(
            budget
                .retry_delay(start + Duration::from_millis(276))
                .is_err()
        );

        budget.reset_after_success();

        assert_eq!(
            budget
                .retry_delay(start + Duration::from_millis(10_000))
                .unwrap(),
            Duration::ZERO
        );
    }
}
