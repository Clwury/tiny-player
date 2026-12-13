#[cfg(test)]
use std::sync::mpsc;
use std::{
    sync::{
        Arc, Condvar, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread,
    time::{Duration, Instant},
};

use crate::backend::{BackendEvent, BackendEventKind, ByteCacheState, PlaybackCacheConfig};
#[cfg(test)]
use crate::render_host::PlaybackSessionId;

use super::super::DemuxInput;
use super::{
    CacheAppendPermit, CacheAppendResult, CacheReadResult, CacheRetryPermit, FfmpegControl,
    HTTP_CACHE_CONTENT_LEN_WAIT, HTTP_CACHE_PARTIAL_READ_MIN_BYTES,
    HTTP_CACHE_PREFETCH_PAUSE_LOG_AFTER, HTTP_CACHE_PREFETCH_PAUSE_LOG_INTERVAL,
    HTTP_CACHE_SIDE_DOWNLOAD_WORKERS, HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES,
    HTTP_CACHE_STARTUP_FIRST_BYTE_TIMEOUT, HTTP_CACHE_WAIT_INTERVAL, HttpCacheConfig,
    HttpCacheRangeKind, HttpReadWaitLogDecision, HttpRingCache, HttpRingCacheShared,
    HttpRingCacheState, PendingHttpDiskCacheWrite, PlaybackRange, PreparedByteAppend,
    RetainedPlaybackSpliceSource, SideDownloadRequest, http_ring_cache_download_loop,
    http_ring_cache_side_download_loop, playback_cache_state_from_http_status,
    reqwest_header_pairs,
};
#[cfg(test)]
use super::{CacheRestartRequest, HTTP_CACHE_PROBE_READ_WAIT};

fn startup_first_byte_wait_timed_out(
    offset: u64,
    total: usize,
    read_started_at: Instant,
    now: Instant,
) -> bool {
    offset == 0
        && total == 0
        && now.saturating_duration_since(read_started_at) >= HTTP_CACHE_STARTUP_FIRST_BYTE_TIMEOUT
}

impl HttpRingCache {
    pub(in crate::backend::ffmpeg) fn set_recovery_input_required(&self, required: bool) {
        if self
            .shared
            .recovery_input_required
            .swap(required, Ordering::AcqRel)
            != required
        {
            self.shared.notify_ready();
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn has_cached_byte_at(&self, offset: u64) -> bool {
        self.shared.has_cached_byte_at(offset)
    }

    pub(in crate::backend::ffmpeg) fn input_progress_generation(&self) -> u64 {
        self.shared
            .input_progress_generation
            .load(Ordering::Acquire)
    }

    pub(in crate::backend::ffmpeg) fn wait_for_input_progress_change(
        &self,
        observed_generation: u64,
        timeout: Duration,
    ) -> bool {
        if self.input_progress_generation() != observed_generation {
            return true;
        }
        let guard = self
            .shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned");
        if self.input_progress_generation() != observed_generation {
            return true;
        }
        if guard.shutdown || self.shared.control.should_stop() {
            return false;
        }
        let (_guard, _) = self
            .shared
            .ready
            .wait_timeout(guard, timeout)
            .expect("HTTP stream cache poisoned");
        self.input_progress_generation() != observed_generation
    }

    pub(in crate::backend::ffmpeg) fn update_demux_high_water_prefetch_paused(
        &self,
        forward_bytes: usize,
        memory_limit_bytes: usize,
        prefetch_queue_full: bool,
        underrun: bool,
    ) -> bool {
        let paused = demux_high_water_prefetch_should_pause(
            forward_bytes,
            memory_limit_bytes,
            prefetch_queue_full,
            underrun,
        );
        let changed = self
            .shared
            .demux_high_water_paused
            .swap(paused, Ordering::AcqRel)
            != paused;
        if changed {
            self.shared.notify_ready();
            tracing::debug!(
                paused,
                forward_bytes,
                memory_limit_bytes,
                prefetch_queue_full,
                underrun,
                high_water_percent = 100,
                "updated HTTP stream cache prefetch pause for demux cache waterline"
            );
        }
        changed
    }

    pub(in crate::backend::ffmpeg::avio) fn spawn(
        url: String,
        http_headers: &[(String, String)],
        content_len_hint: Option<u64>,
        cache_config: &PlaybackCacheConfig,
        control: Arc<FfmpegControl>,
        event_tx: Sender<BackendEvent>,
    ) -> std::result::Result<Self, String> {
        let headers = reqwest_header_pairs(http_headers)?;
        let config = HttpCacheConfig::from_playback_config(cache_config);
        let shared = Arc::new(HttpRingCacheShared {
            state: Mutex::new(
                HttpRingCacheState::new_with_config(0, config)
                    .with_content_len_hint(content_len_hint),
            ),
            ready: Condvar::new(),
            demux_high_water_paused: AtomicBool::new(false),
            recovery_input_required: AtomicBool::new(false),
            active_readers: AtomicU64::new(0),
            cache_config_generation: AtomicU64::new(0),
            input_progress_generation: AtomicU64::new(0),
            control,
            event_tx,
        });
        let worker_shared = Arc::clone(&shared);
        let side_url = url.clone();
        let side_headers = headers.clone();
        thread::Builder::new()
            .name("tiny-http-stream-cache".to_string())
            .spawn(move || http_ring_cache_download_loop(worker_shared, url, headers))
            .map_err(|error| format!("启动 HTTP 视频缓存线程失败：{error}"))?;
        for worker_index in 0..HTTP_CACHE_SIDE_DOWNLOAD_WORKERS {
            let side_worker_shared = Arc::clone(&shared);
            let side_url = side_url.clone();
            let side_headers = side_headers.clone();
            thread::Builder::new()
                .name(format!("tiny-http-stream-cache-side-{worker_index}"))
                .spawn(move || {
                    http_ring_cache_side_download_loop(side_worker_shared, side_url, side_headers)
                })
                .map_err(|error| format!("启动 HTTP 视频缓存辅助线程失败：{error}"))?;
        }

        Ok(Self { shared })
    }

    pub(in crate::backend::ffmpeg) fn apply_cache_config(
        &self,
        cache_config: &PlaybackCacheConfig,
    ) {
        let generation = self
            .shared
            .cache_config_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let config = HttpCacheConfig::from_playback_config(cache_config);
        match self.shared.state.try_lock() {
            Ok(mut state) => {
                let needs_file = state.disk_cache.is_none() && config.disk_cache_bytes.is_some();
                let shrink_limit = config
                    .disk_cache_bytes
                    .unwrap_or_else(|| cache_config.effective_disk_cache_budgets().0);
                let needs_shrink = state
                    .disk_cache
                    .as_ref()
                    .is_some_and(|cache| cache.file_bytes() > shrink_limit);
                if !needs_file && !needs_shrink {
                    state.apply_prepared_cache_config(cache_config);
                    let status = state.take_stream_cache_status_report();
                    drop(state);
                    self.shared.send_stream_cache_status(status);
                    self.shared.notify_ready();
                    return;
                }
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Poisoned(_)) => panic!("HTTP stream cache poisoned"),
        }
        let shared = Arc::clone(&self.shared);
        let cache_config = cache_config.clone();
        if let Err(error) = thread::Builder::new()
            .name("tiny-http-cache-config".to_string())
            .spawn(move || {
                let needs_file = {
                    let state = shared.state.lock().expect("HTTP stream cache poisoned");
                    if shared.cache_config_generation.load(Ordering::Acquire) != generation {
                        return;
                    }
                    state.disk_cache.is_none()
                };
                let config = HttpCacheConfig::from_playback_config(&cache_config);
                let candidate = if needs_file {
                    config.disk_cache_bytes.and_then(|limit| {
                        super::HttpDiskCache::new(
                            limit,
                            config.cache_dir.clone(),
                            config.unlink_files,
                        )
                    })
                } else {
                    None
                };
                let mut state = shared.state.lock().expect("HTTP stream cache poisoned");
                if shared.cache_config_generation.load(Ordering::Acquire) != generation {
                    drop(state);
                    drop(candidate);
                    return;
                }
                state.disk_cache = state.disk_cache.take().or(candidate);
                state.apply_prepared_cache_config(&cache_config);
                let storage = state.disk_cache.as_ref().map(|cache| cache.storage.clone());
                drop(state);
                if let Some(storage) = storage {
                    storage.maintain_file_size();
                }
                let status = {
                    let mut state = shared.state.lock().expect("HTTP stream cache poisoned");
                    if shared.cache_config_generation.load(Ordering::Acquire) != generation {
                        return;
                    }
                    state.take_stream_cache_status_report()
                };
                shared.send_stream_cache_status(status);
                shared.notify_ready();
            })
        {
            tracing::warn!(%error, "failed to defer HTTP cache config update");
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn read_at(
        &self,
        offset: u64,
        output: &mut [u8],
        demux_input: Option<&DemuxInput>,
        mut renew_missing_byte: bool,
    ) -> CacheReadResult {
        if output.is_empty() {
            return CacheReadResult::Data(0);
        }

        // An AVIO read is demand, even when a different decoded stream is full.
        // Drop this before returning so speculative prefetch obeys watermarks again.
        let _demand = HttpReadDemand::new(&self.shared);
        let read_started_at = Instant::now();
        let mut guard = self
            .shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned");
        let mut total = 0usize;
        loop {
            let current_offset = offset.saturating_add(total as u64);
            if let Some(input) = demux_input
                && input.superseded()
            {
                tracing::debug!(
                    current_offset,
                    demux_input_generation = input.generation,
                    "interrupting cached AVIO read for newer demux seek"
                );
                return CacheReadResult::Interrupted;
            }
            guard.side_read_demand = Some(current_offset);
            guard.expire_short_seek();
            guard.maintain_side_downloads(Instant::now());
            if guard.shutdown || self.shared.control.should_stop() {
                tracing::trace!(
                    offset,
                    current_offset,
                    total,
                    requested = output.len(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    seek_generation = self.shared.control.seek_generation(),
                    "HTTP stream cache read interrupted"
                );
                return CacheReadResult::Interrupted;
            }
            if guard
                .content_len
                .is_some_and(|content_len| current_offset >= content_len)
            {
                if total > 0 {
                    tracing::debug!(
                        offset,
                        current_offset,
                        total,
                        requested = output.len(),
                        content_len = ?guard.content_len,
                        "HTTP stream cache read returning partial data at content end"
                    );
                    let status = guard.take_stream_cache_status_report();
                    drop(guard);
                    self.shared.send_stream_cache_status(status);
                    return CacheReadResult::Data(total);
                }
                tracing::debug!(
                    offset,
                    current_offset,
                    requested = output.len(),
                    content_len = ?guard.content_len,
                    "HTTP stream cache read reached content end"
                );
                return CacheReadResult::Eof;
            }
            if let Some(read) = guard.copy_available(current_offset, &mut output[total..]) {
                total = total.saturating_add(read);
                // A metadata read has its own byte demand. Keep forward
                // watermarks tied to the playback cursor while probing the tail.
                if !guard.metadata_probe_active
                    || guard.reader_range_kind == HttpCacheRangeKind::Playback
                {
                    guard.set_reader_offset(offset.saturating_add(total as u64));
                }
                self.shared.notify_ready();
                if total == output.len() || total >= HTTP_CACHE_PARTIAL_READ_MIN_BYTES {
                    let status = guard.take_stream_cache_status_report();
                    drop(guard);
                    self.shared.send_stream_cache_status(status);
                    return CacheReadResult::Data(total);
                }
                continue;
            }
            if total > 0 {
                tracing::trace!(
                    offset,
                    current_offset,
                    total,
                    requested = output.len(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    "HTTP stream cache read returning currently available partial data"
                );
                let status = guard.take_stream_cache_status_report();
                drop(guard);
                self.shared.send_stream_cache_status(status);
                return CacheReadResult::Data(total);
            }
            if let Some(error) = guard.read_error_at(current_offset).cloned()
                && !guard.side_download_may_produce(current_offset)
            {
                tracing::debug!(
                    offset,
                    current_offset,
                    total,
                    requested = output.len(),
                    error_offset = error.offset,
                    error = %error.message,
                    "HTTP stream cache read reached failed byte range"
                );
                return CacheReadResult::Error(error.message);
            }
            if let Some(error) = guard.side_download_error_at(current_offset) {
                return CacheReadResult::Error(error.to_string());
            }
            // Only replace an unfulfilled demand from an older input. Check
            // under the same lock as copy_available so arriving bytes win.
            if std::mem::take(&mut renew_missing_byte)
                && current_offset == guard.next_offset
                && !guard.eof
                && guard.restart_request.is_none()
                && !guard.side_download_may_produce(current_offset)
            {
                guard.request_active_playback_restart_at(current_offset);
                self.shared.notify_ready();
            }
            if (current_offset < guard.base_offset || current_offset > guard.next_offset)
                && !guard.short_seek_may_produce(current_offset)
            {
                tracing::debug!(
                    offset,
                    current_offset,
                    total,
                    requested = output.len(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    active_range_kind = ?guard.active_range_kind,
                    "HTTP stream cache read requesting missing range"
                );
                let status = guard
                    .queue_read_miss_at(current_offset)
                    .then(|| guard.take_stream_cache_status_report())
                    .flatten();
                self.shared.notify_ready();
                self.shared.send_stream_cache_status(status);
            }
            if guard.eof
                && current_offset >= guard.next_offset
                && !guard.side_download_may_produce(current_offset)
            {
                if total > 0 {
                    tracing::debug!(
                        offset,
                        current_offset,
                        total,
                        requested = output.len(),
                        base_offset = guard.base_offset,
                        next_offset = guard.next_offset,
                        "HTTP stream cache read returning partial data at range EOF"
                    );
                    let status = guard.take_stream_cache_status_report();
                    drop(guard);
                    self.shared.send_stream_cache_status(status);
                    return CacheReadResult::Data(total);
                }
                tracing::debug!(
                    offset,
                    current_offset,
                    requested = output.len(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    "HTTP stream cache read reached range EOF"
                );
                return CacheReadResult::Eof;
            }

            let now = Instant::now();
            // A seek back to byte zero has its own downloader retry budget.
            if (guard.metadata_probe_active || guard.request_generation == 0)
                && startup_first_byte_wait_timed_out(offset, total, read_started_at, now)
            {
                tracing::warn!(
                    offset,
                    current_offset,
                    requested = output.len(),
                    waited_ms = now
                        .saturating_duration_since(read_started_at)
                        .as_millis(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    content_len = ?guard.content_len,
                    "HTTP stream cache startup produced no first byte"
                );
                return CacheReadResult::Error("HTTP 视频缓存启播等待首字节超时".to_string());
            }
            let wait_observation = guard
                .read_wait_observation(current_offset, self.shared.prefetch_paused_by_downstream());
            let wait_log_decision = guard.observe_read_wait_log(wait_observation, now);
            let wait_log = match wait_log_decision {
                HttpReadWaitLogDecision::Changed { suppressed_repeats } => {
                    Some(("state_changed", suppressed_repeats, Duration::ZERO))
                }
                HttpReadWaitLogDecision::Summary {
                    repeated_observations,
                    blocked_for,
                } => Some(("summary", repeated_observations, blocked_for)),
                HttpReadWaitLogDecision::Suppressed => None,
            };
            if let Some((log_kind, suppressed_repeats, blocked_for)) = wait_log {
                tracing::debug!(
                    log_kind,
                    suppressed_repeats,
                    blocked_for_ms = blocked_for.as_secs_f64() * 1_000.0,
                    offset,
                    current_offset,
                    total,
                    requested = output.len(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    reader_offset = guard.reader_offset,
                    cached_bytes = guard.cached_bytes(),
                    content_len = ?guard.content_len,
                    active_range_kind = ?guard.active_range_kind,
                    request_generation = guard.request_generation,
                    response_active = guard.continuous_request_active,
                    active_forward_bytes = guard.active_forward_bytes(),
                    active_forward_est_seconds = ?guard.active_forward_est_seconds(guard.raw_input_rate()),
                    range_request_bytes_effective = guard.range_request_bytes_effective(),
                    prefetch_paused = guard.prefetch_paused,
                    restart_pending = guard.restart_request.is_some(),
                    eof = guard.eof,
                    wait_position = wait_observation.position.as_str(),
                    side_download_pending = wait_observation.side_download_pending,
                    demux_prefetch_paused = wait_observation.demux_prefetch_paused,
                    "HTTP stream cache read wait state"
                );
            }
            guard = self
                .shared
                .wait_for_input_change(guard, HTTP_CACHE_WAIT_INTERVAL, demux_input);
        }
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn read_at_for_test(
        &self,
        offset: u64,
        output: &mut [u8],
    ) -> CacheReadResult {
        self.read_at(offset, output, None, false)
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn read_cached_at(
        &self,
        offset: u64,
        output: &mut [u8],
    ) -> CacheReadResult {
        if output.is_empty() {
            return CacheReadResult::Data(0);
        }

        let mut guard = self
            .shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned");
        let deadline = Instant::now()
            .checked_add(HTTP_CACHE_PROBE_READ_WAIT)
            .unwrap_or_else(Instant::now);
        loop {
            guard.maintain_side_downloads(Instant::now());
            if guard.shutdown || self.shared.control.should_interrupt() {
                return CacheReadResult::Interrupted;
            }
            if guard
                .content_len
                .is_some_and(|content_len| offset >= content_len)
            {
                return CacheReadResult::Eof;
            }
            if let Some(read) = guard.copy_available(offset, output) {
                return CacheReadResult::Data(read);
            }
            if let Some(error) = guard.read_error_at(offset).cloned()
                && !guard.side_download_may_produce(offset)
            {
                return CacheReadResult::Error(error.message);
            }
            if let Some(error) = guard.side_download_error_at(offset) {
                return CacheReadResult::Error(error.to_string());
            }
            if offset < guard.base_offset || offset > guard.next_offset {
                // A non-consuming probe must not move the playback response.
                let range_kind = guard.take_range_kind_for_miss(offset);
                let status = (!guard.short_seek_may_produce(offset)
                    && guard.request_side_download_at(offset, range_kind))
                .then(|| guard.take_stream_cache_status_report())
                .flatten();
                self.shared.notify_ready();
                self.shared.send_stream_cache_status(status);
            }
            if guard.eof && offset >= guard.next_offset && !guard.side_download_may_produce(offset)
            {
                return CacheReadResult::Eof;
            }
            if offset < guard.base_offset && !guard.side_download_may_produce(offset) {
                return CacheReadResult::Interrupted;
            }
            let now = Instant::now();
            if now >= deadline {
                return CacheReadResult::WouldBlock;
            }

            let wait_for = (deadline - now).min(HTTP_CACHE_WAIT_INTERVAL);
            guard = self.shared.wait_for_ready_change(guard, wait_for);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn note_reader_offset(
        &self,
        offset: u64,
        range_kind: HttpCacheRangeKind,
    ) {
        let mut guard = self
            .shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned");
        guard.note_seek_offset(offset, range_kind);
        self.shared.notify_ready();
    }

    pub(in crate::backend::ffmpeg::avio) fn range_kind_for_seek(
        &self,
        offset: u64,
        from_end: bool,
    ) -> HttpCacheRangeKind {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .range_kind_for_seek(offset, from_end)
    }

    pub(in crate::backend::ffmpeg::avio) fn begin_metadata_probe(&self) {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .begin_metadata_probe();
        self.shared.notify_ready();
    }

    pub(in crate::backend::ffmpeg) fn finish_metadata_probe(&self) {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .finish_metadata_probe();
        self.shared.notify_ready();
    }

    pub(in crate::backend::ffmpeg::avio) fn content_len(
        &self,
        demux_input: Option<&DemuxInput>,
    ) -> Option<u64> {
        let deadline = Instant::now().checked_add(HTTP_CACHE_CONTENT_LEN_WAIT)?;
        let mut guard = self
            .shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned");
        loop {
            if guard.content_len.is_some()
                || guard.shutdown
                || guard.error.is_some()
                || self.shared.control.should_stop()
                || demux_input.is_some_and(DemuxInput::superseded)
            {
                return guard.content_len;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait_for = (deadline - now).min(HTTP_CACHE_WAIT_INTERVAL);
            guard = self
                .shared
                .wait_for_input_change(guard, wait_for, demux_input);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn shutdown(&self) {
        let mut guard = self
            .shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned");
        guard.shutdown = true;
        self.shared.notify_ready();
    }

    pub(in crate::backend::ffmpeg) fn set_duration_seconds(&self, duration_seconds: Option<f64>) {
        let duration_seconds =
            duration_seconds.filter(|duration| duration.is_finite() && *duration > 0.0);
        match self.shared.state.try_lock() {
            Ok(mut guard) => guard.duration_seconds = duration_seconds,
            Err(TryLockError::WouldBlock) => {
                let shared = Arc::clone(&self.shared);
                if let Err(error) = thread::Builder::new()
                    .name("tiny-http-cache-duration".to_string())
                    .spawn(move || {
                        shared
                            .state
                            .lock()
                            .expect("HTTP stream cache poisoned")
                            .duration_seconds = duration_seconds;
                        shared.notify_ready();
                    })
                {
                    tracing::warn!(%error, "failed to defer contended HTTP cache duration update");
                }
                return;
            }
            Err(TryLockError::Poisoned(_)) => panic!("HTTP stream cache poisoned"),
        }
        self.shared.notify_ready();
    }

    pub(in crate::backend::ffmpeg) fn try_playback_byte_cache_status(
        &self,
    ) -> Option<ByteCacheState> {
        let guard = match self.shared.state.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(_)) => panic!("HTTP stream cache poisoned"),
        };
        Some(guard.stream_cache_status())
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn from_state_for_test(state: HttpRingCacheState) -> Self {
        let (event_tx, _) = mpsc::channel();
        Self {
            shared: Arc::new(HttpRingCacheShared {
                state: Mutex::new(state),
                ready: Condvar::new(),
                demux_high_water_paused: AtomicBool::new(false),
                recovery_input_required: AtomicBool::new(false),
                active_readers: AtomicU64::new(0),
                cache_config_generation: AtomicU64::new(0),
                input_progress_generation: AtomicU64::new(0),
                control: Arc::new(FfmpegControl::new(PlaybackSessionId::default())),
                event_tx,
            }),
        }
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg::avio) fn shared_for_download_test(
        &self,
    ) -> Arc<HttpRingCacheShared> {
        Arc::clone(&self.shared)
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn control_for_test(&self) -> Arc<FfmpegControl> {
        Arc::clone(&self.shared.control)
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn reader_offset_for_test(&self) -> u64 {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .reader_offset
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn next_offset_for_test(&self) -> u64 {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .next_offset
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn has_restart_request_for_test(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .restart_request
            .is_some()
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn side_download_requests_for_test(
        &self,
    ) -> Vec<CacheRestartRequest> {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .side_download_requests
            .iter()
            .map(|request| request.restart_request())
            .collect()
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn memory_capacity_for_test(&self) -> usize {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .config
            .memory_capacity
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn range_request_bytes_for_test(&self) -> u64 {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .config
            .range_request_bytes
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg) fn is_shutdown_for_test(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .shutdown
    }
}

fn demux_high_water_prefetch_should_pause(
    forward_bytes: usize,
    memory_limit_bytes: usize,
    prefetch_queue_full: bool,
    underrun: bool,
) -> bool {
    if underrun {
        return false;
    }
    // The demuxer owns the media byte/time limit. A second 90%/75% band here
    // stalls refill after a cached seek and drains the live HTTP response into
    // tiny demand reads. Resume as soon as demux has room, including when an
    // explicit time target (without a byte limit) stops prefetch.
    prefetch_queue_full || (memory_limit_bytes > 0 && forward_bytes >= memory_limit_bytes)
}

impl HttpRingCacheShared {
    fn write_disk_cache_outside_state_lock(
        &self,
        offset: u64,
        data: &[u8],
        range_kind: HttpCacheRangeKind,
    ) -> Option<PendingHttpDiskCacheWrite> {
        // Media payloads are stored by the demux cache. Keep the small file
        // header and explicit metadata probes, not a second copy of the movie.
        let data = if range_kind == HttpCacheRangeKind::TailMetadataProbe {
            data
        } else {
            let remaining = HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES.checked_sub(offset)?;
            &data[..data.len().min(remaining as usize)]
        };
        let (block, storage) = {
            let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
            if !guard.disk_cache_writable {
                return None;
            }
            let cache = guard.disk_cache.as_mut()?;
            (
                cache.reserve_write(offset, data.len())?,
                cache.storage.clone(),
            )
        };
        let result = block.write(data);
        if !storage.accepts(&block) {
            drop(block);
            storage.maintain_file_size();
            return None;
        }
        Some(PendingHttpDiskCacheWrite {
            block,
            result,
            storage,
        })
    }

    fn prefetch_paused_by_downstream(&self) -> bool {
        let input_required = self.active_readers.load(Ordering::Acquire) > 0
            || self.recovery_input_required.load(Ordering::Acquire)
            || self.control.is_output_rebuffer_paused();
        !input_required && self.demux_high_water_paused.load(Ordering::Acquire)
    }

    fn notify_ready(&self) {
        self.control.wake();
        self.ready.notify_all();
    }

    fn wait_for_ready_change<'a>(
        &'a self,
        guard: MutexGuard<'a, HttpRingCacheState>,
        timeout: Duration,
    ) -> MutexGuard<'a, HttpRingCacheState> {
        self.wait_for_input_change(guard, timeout, None)
    }

    fn wait_for_input_change<'a>(
        &'a self,
        guard: MutexGuard<'a, HttpRingCacheState>,
        timeout: Duration,
        demux_input: Option<&DemuxInput>,
    ) -> MutexGuard<'a, HttpRingCacheState> {
        let observed_generation = self.control.wake_generation();
        // Demux seeks publish without this mutex. Check after observing the
        // wake counter so cancellation cannot be lost just before sleeping.
        if demux_input.is_some_and(DemuxInput::superseded) {
            return guard;
        }
        drop(guard);
        self.control
            .wait_for_wake_change(observed_generation, timeout);
        self.state.lock().expect("HTTP stream cache poisoned")
    }

    pub(in crate::backend::ffmpeg::avio) fn should_stop(&self) -> bool {
        self.control.should_stop()
            || self
                .state
                .lock()
                .expect("HTTP stream cache poisoned")
                .shutdown
    }

    pub(in crate::backend::ffmpeg::avio) fn take_restart_offset(&self) -> Option<u64> {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        let request = guard.restart_request.take()?;
        guard.restart_at_with_kind(request.offset, request.range_kind);
        self.notify_ready();
        Some(request.offset)
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg::avio) fn download_generation(&self) -> u64 {
        self.state
            .lock()
            .expect("HTTP stream cache poisoned")
            .request_generation
    }

    pub(in crate::backend::ffmpeg::avio) fn set_download_active(
        &self,
        generation: u64,
        active: bool,
    ) {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        if generation == guard.request_generation {
            guard.continuous_request_active = active;
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn begin_download_at(
        &self,
        offset: u64,
    ) -> Option<PlaybackRange> {
        let guard = self.state.lock().expect("HTTP stream cache poisoned");
        if offset != guard.next_offset || guard.restart_request.is_some() {
            return None;
        }
        // Capture the cursor and generation together. A retained prefix or a
        // partial response advances next_offset and ends the first-byte wait.
        let fresh = guard.active_range_kind == HttpCacheRangeKind::Playback
            && offset == guard.base_offset
            && offset == guard.active_request_start_offset;
        let configured = guard.range_request_bytes_effective();
        Some(PlaybackRange {
            offset,
            generation: guard.request_generation,
            content_len: guard.content_len,
            continuous: guard.config.continuous_playback_requests,
            request_bytes: if fresh {
                configured.min(HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES)
            } else {
                configured
            },
            seek_start: fresh
                && guard.request_generation != 0
                && !guard.metadata_probe_active
                && !guard.cached_range_contains(offset),
        })
    }

    pub(in crate::backend::ffmpeg::avio) fn download_offset(&self) -> u64 {
        self.state
            .lock()
            .expect("HTTP stream cache poisoned")
            .next_offset
    }

    pub(in crate::backend::ffmpeg::avio) fn request_cancelled(
        &self,
        generation: u64,
        side: Option<SideDownloadRequest>,
    ) -> bool {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        guard.expire_short_seek();
        guard.maintain_side_downloads(Instant::now());
        guard.shutdown
            || self.control.should_stop()
            || generation != guard.request_generation
            || (side.is_none() && guard.restart_request.is_some())
            || side.is_some_and(|request| !guard.side_download_active.contains(&request))
    }

    pub(in crate::backend::ffmpeg::avio) fn set_error_at(
        &self,
        generation: Option<u64>,
        offset: u64,
        error: String,
    ) -> bool {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        if generation
            .is_some_and(|id| guard.request_generation != id || guard.restart_request.is_some())
        {
            return false;
        }
        tracing::warn!(offset, ?generation, %error, "HTTP video stream cache range failed");
        guard.set_read_error(offset, error);
        self.notify_ready();
        true
    }

    pub(in crate::backend::ffmpeg::avio) fn reader_offset_now(&self) -> u64 {
        self.state
            .lock()
            .expect("HTTP stream cache poisoned")
            .reader_offset
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_retry_delay(
        &self,
        delay: Duration,
        generation: u64,
        side: Option<SideDownloadRequest>,
    ) -> bool {
        let deadline = Instant::now()
            .checked_add(delay)
            .unwrap_or_else(Instant::now);
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        loop {
            guard.maintain_side_downloads(Instant::now());
            if guard.shutdown || self.control.should_stop() {
                return false;
            }
            if guard.restart_request.is_some()
                || guard.request_generation != generation
                || side.is_some_and(|request| !guard.side_download_active.contains(&request))
            {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            guard = self.wait_for_ready_change(guard, deadline - now);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_reader_at_or_restart(
        &self,
        offset: u64,
    ) -> CacheRetryPermit {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        loop {
            if guard.shutdown || self.control.should_stop() {
                return CacheRetryPermit::Stopped;
            }
            if let Some(request) = guard.restart_request.take() {
                guard.restart_at_with_kind(request.offset, request.range_kind);
                self.notify_ready();
                return CacheRetryPermit::Restart(request.offset);
            }
            if guard.reader_offset >= offset {
                return CacheRetryPermit::Ready;
            }
            guard = self.wait_for_ready_change(guard, HTTP_CACHE_WAIT_INTERVAL);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_restart_after_error(
        &self,
        offset: u64,
    ) -> CacheRetryPermit {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        loop {
            if guard.shutdown || self.control.should_stop() {
                return CacheRetryPermit::Stopped;
            }
            if let Some(request) = guard.restart_request.take() {
                guard.restart_at_with_kind(request.offset, request.range_kind);
                self.notify_ready();
                return CacheRetryPermit::Restart(request.offset);
            }
            if guard.read_error_at(offset).is_none() {
                return CacheRetryPermit::Ready;
            }
            guard = self.wait_for_ready_change(guard, HTTP_CACHE_WAIT_INTERVAL);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn mark_eof(&self, generation: u64) -> bool {
        let status = {
            let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
            if guard.request_generation != generation || guard.restart_request.is_some() {
                return false;
            }
            guard.eof = true;
            guard.take_stream_cache_status_report()
        };
        self.send_stream_cache_status(status);
        self.notify_ready();
        true
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_restart_after_eof(&self) -> Option<u64> {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        loop {
            if guard.shutdown || self.control.should_stop() {
                return None;
            }
            if let Some(request) = guard.restart_request.take() {
                guard.restart_at_with_kind(request.offset, request.range_kind);
                self.notify_ready();
                return Some(request.offset);
            }
            guard = self.wait_for_ready_change(guard, HTTP_CACHE_WAIT_INTERVAL);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_side_download_request(
        &self,
    ) -> Option<SideDownloadRequest> {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        loop {
            if guard.shutdown || self.control.should_stop() {
                return None;
            }
            if let Some(request) = guard.take_side_download_request() {
                return Some(request);
            }
            guard = self.wait_for_ready_change(guard, HTTP_CACHE_WAIT_INTERVAL);
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn finish_side_download(
        &self,
        request: SideDownloadRequest,
        completed: bool,
    ) {
        let status = {
            let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
            guard.finish_side_download_request(request, completed && !self.control.should_stop());
            guard.take_stream_cache_status_report()
        };
        self.send_stream_cache_status(status);
        self.notify_ready();
    }

    pub(in crate::backend::ffmpeg::avio) fn finish_side_download_with_error(
        &self,
        request: SideDownloadRequest,
        error_offset: u64,
        error: String,
    ) {
        let (status, affects_reader) = {
            let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
            if request.generation != guard.request_generation
                || !guard.side_download_active.contains(&request)
            {
                guard.finish_side_download_request(request, false);
                return;
            }
            let affects_reader = request.range_kind == HttpCacheRangeKind::Playback
                && request.contains(guard.reader_offset);
            guard.finish_side_download_request(request, false);
            guard.record_side_download_error(request, error_offset, error.clone());
            if affects_reader {
                guard.set_read_error(error_offset, error.clone());
            }
            (guard.take_stream_cache_status_report(), affects_reader)
        };
        if affects_reader {
            tracing::warn!(
                request_offset = request.offset,
                error_offset,
                %error,
                "HTTP playback side range failed at the active reader"
            );
        } else {
            tracing::warn!(
                request_offset = request.offset,
                error_offset,
                range_kind = ?request.range_kind,
                %error,
                "HTTP background side range failed without poisoning playback"
            );
        }
        self.send_stream_cache_status(status);
        self.notify_ready();
    }

    pub(in crate::backend::ffmpeg::avio) fn set_content_len(
        &self,
        generation: u64,
        content_len: Option<u64>,
    ) {
        if let Some(content_len) = content_len {
            let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
            if generation != guard.request_generation {
                return;
            }
            guard.content_len = Some(content_len);
            self.notify_ready();
        }
    }

    pub(in crate::backend::ffmpeg::avio) fn content_len_now(&self) -> Option<u64> {
        self.state
            .lock()
            .expect("HTTP stream cache poisoned")
            .content_len
    }

    pub(in crate::backend::ffmpeg::avio) fn chunk_size(&self) -> usize {
        self.state
            .lock()
            .expect("HTTP stream cache poisoned")
            .config
            .chunk_size
    }

    pub(in crate::backend::ffmpeg::avio) fn has_cached_byte_at(&self, offset: u64) -> bool {
        self.state
            .lock()
            .expect("HTTP stream cache poisoned")
            .cached_range_contains(offset)
    }

    fn finish_retained_playback_splice_without_state_lock<'a>(
        &'a self,
        guard: MutexGuard<'a, HttpRingCacheState>,
        offset: u64,
        mut source: RetainedPlaybackSpliceSource,
    ) -> (MutexGuard<'a, HttpRingCacheState>, Option<u64>) {
        drop(guard);
        let prepared = source.split_prepared_pages();
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        let next_offset = guard.finish_retained_playback_splice(offset, source, prepared);
        (guard, next_offset)
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_append_capacity(
        &self,
        offset: u64,
    ) -> CacheAppendPermit {
        self.wait_for_download_capacity(offset, None)
    }

    pub(in crate::backend::ffmpeg::avio) fn wait_for_download_capacity(
        &self,
        offset: u64,
        generation: Option<u64>,
    ) -> CacheAppendPermit {
        let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
        let mut logged_prefetch_pause = false;
        let mut prefetch_pause_started_at = None;
        let mut next_prefetch_pause_log_at = None;
        let mut demux_prefetch_pause_started_at = None;
        let mut next_demux_prefetch_log_at = None;
        let mut demux_prefetch_waits = 0u64;
        loop {
            guard.expire_short_seek();
            if guard.shutdown || self.control.should_stop() {
                return CacheAppendPermit::Stopped;
            }
            if let Some(request) = guard.restart_request.take() {
                guard.restart_at_with_kind(request.offset, request.range_kind);
                self.notify_ready();
                return CacheAppendPermit::Restart(request.offset);
            }
            if offset != guard.next_offset
                || generation.is_some_and(|generation| generation != guard.request_generation)
            {
                return CacheAppendPermit::Restart(guard.next_offset);
            }
            // A splice skips bytes in the download cursor and therefore needs
            // a new HTTP request. Keep a live continuous response, like mpv's
            // AVIO stream, even when it overlaps retained seek-cache bytes.
            // Retained splices remain available before opening a response and
            // for bounded requests that use proactive continuations.
            if (generation.is_none() || !guard.config.continuous_playback_requests)
                && let Some(source) = guard.take_retained_playback_splice_source(offset)
            {
                let (next_guard, next_offset) =
                    self.finish_retained_playback_splice_without_state_lock(guard, offset, source);
                guard = next_guard;
                if let Some(next_offset) = next_offset {
                    self.notify_ready();
                    return CacheAppendPermit::Restart(next_offset);
                }
            }
            if self.prefetch_paused_by_downstream() {
                let now = Instant::now();
                let started_at = *demux_prefetch_pause_started_at.get_or_insert(now);
                demux_prefetch_waits = demux_prefetch_waits.saturating_add(1);
                if next_demux_prefetch_log_at.is_none_or(|deadline| now >= deadline) {
                    tracing::debug!(
                        offset,
                        paused_ms =
                            now.saturating_duration_since(started_at).as_secs_f64() * 1000.0,
                        wait_count = demux_prefetch_waits,
                        cached_bytes = guard.cached_bytes(),
                        reader_offset = guard.reader_offset,
                        reason = "demux_prefetch_limit",
                        "HTTP stream cache prefetch paused at demux limit"
                    );
                    next_demux_prefetch_log_at = now.checked_add(Duration::from_secs(1));
                }
                guard = self.wait_for_ready_change(guard, HTTP_CACHE_WAIT_INTERVAL);
                continue;
            }
            demux_prefetch_pause_started_at = None;
            next_demux_prefetch_log_at = None;
            demux_prefetch_waits = 0;
            let capacity = guard.append_capacity_from(offset);
            if capacity > 0 {
                return CacheAppendPermit::Ready(capacity);
            }
            let now = Instant::now();
            let pause_started = *prefetch_pause_started_at.get_or_insert(now);
            let active_reader_offset = guard.reader_offset.max(guard.base_offset);
            let buffered_ahead = offset.saturating_sub(active_reader_offset);
            let target_readahead_bytes = guard.target_readahead_bytes();
            let resume_readahead_bytes = guard.resume_readahead_bytes(target_readahead_bytes);
            if !logged_prefetch_pause {
                tracing::debug!(
                    offset,
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    reader_offset = guard.reader_offset,
                    active_reader_offset,
                    buffered_ahead,
                    target_readahead_bytes,
                    resume_readahead_bytes,
                    cached_bytes = guard.cached_bytes(),
                    content_len = ?guard.content_len,
                    active_range_kind = ?guard.active_range_kind,
                    prefetch_paused = guard.prefetch_paused,
                    eof = guard.eof,
                    "HTTP stream cache prefetch paused waiting for reader"
                );
                logged_prefetch_pause = true;
                next_prefetch_pause_log_at = now.checked_add(HTTP_CACHE_PREFETCH_PAUSE_LOG_AFTER);
            } else if next_prefetch_pause_log_at.is_some_and(|deadline| now >= deadline) {
                tracing::debug!(
                    offset,
                    paused_ms = now.saturating_duration_since(pause_started).as_millis(),
                    base_offset = guard.base_offset,
                    next_offset = guard.next_offset,
                    reader_offset = guard.reader_offset,
                    active_reader_offset,
                    buffered_ahead,
                    target_readahead_bytes,
                    resume_readahead_bytes,
                    cached_bytes = guard.cached_bytes(),
                    content_len = ?guard.content_len,
                    active_range_kind = ?guard.active_range_kind,
                    prefetch_paused = guard.prefetch_paused,
                    eof = guard.eof,
                    "HTTP stream cache prefetch still paused waiting for reader"
                );
                next_prefetch_pause_log_at =
                    now.checked_add(HTTP_CACHE_PREFETCH_PAUSE_LOG_INTERVAL);
            }
            guard = self.wait_for_ready_change(guard, HTTP_CACHE_WAIT_INTERVAL);
        }
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg::avio) fn append_capacity_now(
        &self,
        offset: u64,
    ) -> CacheAppendPermit {
        let (permit, status) = {
            let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
            if guard.shutdown || self.control.should_stop() {
                return CacheAppendPermit::Stopped;
            }
            if let Some(request) = guard.restart_request.take() {
                guard.restart_at_with_kind(request.offset, request.range_kind);
                self.notify_ready();
                return CacheAppendPermit::Restart(request.offset);
            }
            if let Some(source) = guard.take_retained_playback_splice_source(offset) {
                let (next_guard, next_offset) =
                    self.finish_retained_playback_splice_without_state_lock(guard, offset, source);
                guard = next_guard;
                if let Some(next_offset) = next_offset {
                    self.notify_ready();
                    return CacheAppendPermit::Restart(next_offset);
                }
            }
            let capacity = if self.prefetch_paused_by_downstream() {
                0
            } else {
                guard.append_capacity_from(offset)
            };
            let status = (capacity == 0)
                .then(|| guard.take_stream_cache_status_report())
                .flatten();
            let permit = if capacity > 0 {
                CacheAppendPermit::Ready(capacity)
            } else {
                CacheAppendPermit::Full
            };
            (permit, status)
        };
        if let Some(status) = status {
            let _ = self.event_tx.send(BackendEvent::new(
                self.control.session_id(),
                BackendEventKind::CacheStateChanged(playback_cache_state_from_http_status(status)),
            ));
        }
        permit
    }

    fn send_stream_cache_status(&self, status: Option<ByteCacheState>) {
        if let Some(status) = status {
            let _ = self.event_tx.send(BackendEvent::new(
                self.control.session_id(),
                BackendEventKind::CacheStateChanged(playback_cache_state_from_http_status(status)),
            ));
        }
    }

    fn send_cache_events(&self, status: Option<ByteCacheState>) {
        self.send_stream_cache_status(status);
    }

    #[cfg(test)]
    pub(in crate::backend::ffmpeg::avio) fn append_or_restart(
        &self,
        offset: u64,
        data: &[u8],
    ) -> CacheAppendResult {
        self.append_download_bytes(self.download_generation(), offset, data)
    }

    pub(in crate::backend::ffmpeg::avio) fn append_download_bytes(
        &self,
        generation: u64,
        offset: u64,
        data: &[u8],
    ) -> CacheAppendResult {
        let prepared = PreparedByteAppend::from_bytes(data);
        let disk_write =
            self.write_disk_cache_outside_state_lock(offset, data, HttpCacheRangeKind::Playback);
        finish_http_disk_write(disk_write, |disk_write| {
            let (result, status) = {
                let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
                if guard.shutdown || self.control.should_stop() {
                    return CacheAppendResult::Stopped;
                }
                if let Some(request) = guard.restart_request.take() {
                    guard.restart_at_with_kind(request.offset, request.range_kind);
                    self.notify_ready();
                    return CacheAppendResult::Restart(request.offset);
                }
                if guard.request_generation != generation {
                    return CacheAppendResult::Restart(guard.next_offset);
                }
                if !guard.append_prepared_at_after_disk_write(offset, data, prepared, disk_write) {
                    return CacheAppendResult::Restart(offset);
                }
                guard.clear_read_error_covered_by(offset, data.len());
                (
                    CacheAppendResult::Appended,
                    guard.take_stream_cache_status_report(),
                )
            };
            self.input_progress_generation
                .fetch_add(1, Ordering::AcqRel);
            self.notify_ready();
            self.send_cache_events(status);
            result
        })
    }

    pub(in crate::backend::ffmpeg::avio) fn append_side_download_or_stop(
        &self,
        request: SideDownloadRequest,
        offset: u64,
        data: &[u8],
    ) -> CacheAppendResult {
        let prepared = PreparedByteAppend::from_bytes(data);
        let disk_write = self.write_disk_cache_outside_state_lock(offset, data, request.range_kind);
        finish_http_disk_write(disk_write, |disk_write| {
            let status = {
                let mut guard = self.state.lock().expect("HTTP stream cache poisoned");
                guard.maintain_side_downloads(Instant::now());
                if guard.shutdown || self.control.should_stop() {
                    return CacheAppendResult::Stopped;
                }
                if !guard.side_download_active.contains(&request) {
                    return CacheAppendResult::Stopped;
                }
                if guard.request_generation != request.generation {
                    return CacheAppendResult::Stopped;
                }
                if !guard.append_retained_prepared_at_protected_after_disk_write(
                    offset,
                    data,
                    prepared,
                    request.restart_request(),
                    disk_write,
                ) {
                    return CacheAppendResult::Restart(offset);
                }
                guard.clear_read_error_covered_by(offset, data.len());
                guard.take_stream_cache_status_report()
            };
            self.input_progress_generation
                .fetch_add(1, Ordering::AcqRel);
            self.notify_ready();
            self.send_cache_events(status);
            CacheAppendResult::Appended
        })
    }
}

// Run after publication or rejection has released the last write lease and
// the HTTP state lock, including restart/shutdown/changed-quota early exits.
pub(in crate::backend::ffmpeg::avio::cache) fn finish_http_disk_write<T>(
    write: Option<PendingHttpDiskCacheWrite>,
    publish: impl FnOnce(Option<PendingHttpDiskCacheWrite>) -> T,
) -> T {
    let storage = write.as_ref().map(|write| write.storage.clone());
    let result = publish(write);
    if let Some(storage) = storage {
        storage.maintain_file_size();
    }
    result
}

struct HttpReadDemand<'a>(&'a HttpRingCacheShared);

impl<'a> HttpReadDemand<'a> {
    fn new(shared: &'a HttpRingCacheShared) -> Self {
        shared.active_readers.fetch_add(1, Ordering::AcqRel);
        shared.notify_ready();
        Self(shared)
    }
}

impl Drop for HttpReadDemand<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .expect("HTTP stream cache poisoned")
            .side_read_demand = None;
        self.0.active_readers.fetch_sub(1, Ordering::AcqRel);
        self.0.notify_ready();
    }
}

#[cfg(test)]
mod startup_wait_tests {
    use std::time::Instant;

    use super::{HTTP_CACHE_STARTUP_FIRST_BYTE_TIMEOUT, startup_first_byte_wait_timed_out};

    #[test]
    fn startup_first_byte_wait_only_times_out_an_empty_read_at_stream_start() {
        let started_at = Instant::now();
        let deadline = started_at + HTTP_CACHE_STARTUP_FIRST_BYTE_TIMEOUT;

        assert!(startup_first_byte_wait_timed_out(
            0, 0, started_at, deadline
        ));
        assert!(!startup_first_byte_wait_timed_out(
            1, 0, started_at, deadline
        ));
        assert!(!startup_first_byte_wait_timed_out(
            0, 1, started_at, deadline
        ));
    }
}
