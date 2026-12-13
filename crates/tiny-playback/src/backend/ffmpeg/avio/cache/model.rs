use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64},
        mpsc::Sender,
    },
    time::{Duration, Instant},
};

use crate::backend::ffmpeg::disk_cache::{BoundedDiskFile, DiskBlock};
use crate::backend::{BackendEvent, ByteCacheState, CacheUnlinkPolicy};

use super::{ByteRingBuffer, FfmpegControl};

#[derive(Clone)]
pub(in crate::backend::ffmpeg) struct HttpRingCache {
    pub(in crate::backend::ffmpeg::avio::cache) shared: Arc<HttpRingCacheShared>,
}

pub(in crate::backend::ffmpeg::avio) struct HttpRingCacheShared {
    pub(in crate::backend::ffmpeg::avio::cache) state: Mutex<HttpRingCacheState>,
    pub(in crate::backend::ffmpeg::avio::cache) ready: Condvar,
    pub(in crate::backend::ffmpeg::avio::cache) demux_high_water_paused: AtomicBool,
    pub(in crate::backend::ffmpeg::avio::cache) recovery_input_required: AtomicBool,
    pub(in crate::backend::ffmpeg::avio::cache) active_readers: AtomicU64,
    pub(in crate::backend::ffmpeg::avio::cache) cache_config_generation: AtomicU64,
    pub(in crate::backend::ffmpeg::avio::cache) input_progress_generation: AtomicU64,
    pub(in crate::backend::ffmpeg::avio::cache) control: Arc<FfmpegControl>,
    pub(in crate::backend::ffmpeg::avio::cache) event_tx: Sender<BackendEvent>,
}

pub(in crate::backend::ffmpeg::avio) struct PlaybackRange {
    pub(in crate::backend::ffmpeg::avio) offset: u64,
    pub(in crate::backend::ffmpeg::avio) generation: u64,
    pub(in crate::backend::ffmpeg::avio) content_len: Option<u64>,
    pub(in crate::backend::ffmpeg::avio) request_bytes: u64,
    pub(in crate::backend::ffmpeg::avio) continuous: bool,
    pub(in crate::backend::ffmpeg::avio) seek_start: bool,
}

pub(in crate::backend::ffmpeg) struct HttpRingCacheState {
    pub(in crate::backend::ffmpeg::avio::cache) buffer: ByteRingBuffer,
    pub(in crate::backend::ffmpeg) base_offset: u64,
    pub(in crate::backend::ffmpeg) next_offset: u64,
    pub(in crate::backend::ffmpeg::avio::cache) active_request_start_offset: u64,
    pub(in crate::backend::ffmpeg::avio::cache) retained_ranges: VecDeque<RetainedCacheRange>,
    pub(in crate::backend::ffmpeg::avio::cache) disk_cache: Option<HttpDiskCache>,
    pub(in crate::backend::ffmpeg::avio::cache) disk_cache_writable: bool,
    pub(in crate::backend::ffmpeg::avio::cache) config: HttpCacheConfig,
    pub(in crate::backend::ffmpeg::avio::cache) active_range_kind: HttpCacheRangeKind,
    pub(in crate::backend::ffmpeg::avio::cache) pending_seek_range_kind:
        Option<(u64, HttpCacheRangeKind)>,
    pub(in crate::backend::ffmpeg::avio::cache) metadata_probe_active: bool,
    pub(in crate::backend::ffmpeg::avio::cache) reader_range_kind: HttpCacheRangeKind,
    pub(in crate::backend::ffmpeg::avio::cache) side_read_demand: Option<u64>,
    pub(in crate::backend::ffmpeg::avio::cache) reader_offset: u64,
    pub(in crate::backend::ffmpeg::avio::cache) request_generation: u64,
    pub(in crate::backend::ffmpeg::avio::cache) continuous_request_active: bool,
    pub(in crate::backend::ffmpeg::avio::cache) short_seek_target: Option<(u64, Instant)>,
    pub(in crate::backend::ffmpeg::avio::cache) byte_level_seeks: u64,
    pub(in crate::backend::ffmpeg::avio::cache) input_rate_samples: VecDeque<InputRateSample>,
    pub(in crate::backend::ffmpeg::avio::cache) retained_access_generation: u64,
    pub(in crate::backend::ffmpeg::avio::cache) duration_seconds: Option<f64>,
    pub(in crate::backend::ffmpeg::avio::cache) prefetch_paused: bool,
    pub(in crate::backend::ffmpeg::avio::cache) content_len: Option<u64>,
    pub(in crate::backend::ffmpeg) eof: bool,
    pub(in crate::backend::ffmpeg::avio::cache) shutdown: bool,
    pub(in crate::backend::ffmpeg::avio::cache) restart_request: Option<CacheRestartRequest>,
    pub(in crate::backend::ffmpeg::avio::cache) side_download_requests:
        VecDeque<SideDownloadRequest>,
    pub(in crate::backend::ffmpeg::avio::cache) side_download_active: Vec<SideDownloadRequest>,
    pub(in crate::backend::ffmpeg::avio::cache) next_side_request_id: u64,
    pub(in crate::backend::ffmpeg::avio::cache) side_download_errors: VecDeque<SideDownloadError>,
    pub(in crate::backend::ffmpeg::avio::cache) error: Option<HttpCacheReadError>,
    pub(in crate::backend::ffmpeg::avio::cache) last_reported_status: Option<ByteCacheState>,
    pub(in crate::backend::ffmpeg::avio::cache) read_wait_log_state: Option<HttpReadWaitLogState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::backend::ffmpeg::avio::cache) enum HttpReadWaitPosition {
    BeforeActiveRange,
    WithinActiveRange,
    AtAppendEdge,
    AheadOfActiveRange,
}

impl HttpReadWaitPosition {
    pub(in crate::backend::ffmpeg::avio::cache) fn as_str(self) -> &'static str {
        match self {
            Self::BeforeActiveRange => "before_active_range",
            Self::WithinActiveRange => "within_active_range",
            Self::AtAppendEdge => "at_append_edge",
            Self::AheadOfActiveRange => "ahead_of_active_range",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::backend::ffmpeg::avio::cache) struct HttpReadWaitObservation {
    pub(in crate::backend::ffmpeg::avio::cache) position: HttpReadWaitPosition,
    pub(in crate::backend::ffmpeg::avio::cache) active_range_kind: HttpCacheRangeKind,
    pub(in crate::backend::ffmpeg::avio::cache) prefetch_paused: bool,
    pub(in crate::backend::ffmpeg::avio::cache) demux_prefetch_paused: bool,
    pub(in crate::backend::ffmpeg::avio::cache) restart_pending: bool,
    pub(in crate::backend::ffmpeg::avio::cache) side_download_pending: bool,
    pub(in crate::backend::ffmpeg::avio::cache) eof: bool,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::backend::ffmpeg::avio::cache) struct HttpReadWaitLogState {
    pub(in crate::backend::ffmpeg::avio::cache) observation: HttpReadWaitObservation,
    pub(in crate::backend::ffmpeg::avio::cache) started_at: Instant,
    pub(in crate::backend::ffmpeg::avio::cache) last_logged_at: Instant,
    pub(in crate::backend::ffmpeg::avio::cache) suppressed_repeats: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::backend::ffmpeg::avio::cache) enum HttpReadWaitLogDecision {
    Changed {
        suppressed_repeats: u64,
    },
    Summary {
        repeated_observations: u64,
        blocked_for: Duration,
    },
    Suppressed,
}

pub(in crate::backend::ffmpeg) enum CacheReadResult {
    Data(usize),
    Eof,
    #[cfg(test)]
    WouldBlock,
    Interrupted,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::backend::ffmpeg::avio::cache) struct HttpCacheReadError {
    pub(in crate::backend::ffmpeg::avio::cache) offset: u64,
    pub(in crate::backend::ffmpeg::avio::cache) message: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::backend::ffmpeg) struct HttpPlaybackBufferRange {
    pub(in crate::backend::ffmpeg) start_offset: u64,
    pub(in crate::backend::ffmpeg) end_offset: u64,
    pub(in crate::backend::ffmpeg) content_len: u64,
}

pub(in crate::backend::ffmpeg::avio) enum CacheAppendPermit {
    Ready(usize),
    #[cfg(test)]
    Full,
    Restart(u64),
    Stopped,
}

pub(in crate::backend::ffmpeg::avio) enum CacheAppendResult {
    Appended,
    Restart(u64),
    Stopped,
}

pub(in crate::backend::ffmpeg::avio) enum CacheRetryPermit {
    Ready,
    Restart(u64),
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::backend::ffmpeg) enum HttpCacheRangeKind {
    Playback,
    TailMetadataProbe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::backend::ffmpeg) struct CacheRestartRequest {
    pub(in crate::backend::ffmpeg) generation: u64,
    pub(in crate::backend::ffmpeg) offset: u64,
    pub(in crate::backend::ffmpeg) range_kind: HttpCacheRangeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::backend::ffmpeg::avio) struct SideDownloadRequest {
    pub(in crate::backend::ffmpeg::avio) id: u64,
    pub(in crate::backend::ffmpeg::avio) generation: u64,
    pub(in crate::backend::ffmpeg::avio) offset: u64,
    pub(in crate::backend::ffmpeg::avio) end_offset: u64,
    pub(in crate::backend::ffmpeg::avio) range_kind: HttpCacheRangeKind,
    pub(in crate::backend::ffmpeg::avio) deadline: Instant,
}

impl SideDownloadRequest {
    pub(in crate::backend::ffmpeg::avio) fn contains(self, offset: u64) -> bool {
        self.offset <= offset && offset < self.end_offset
    }

    pub(in crate::backend::ffmpeg::avio::cache) fn restart_request(self) -> CacheRestartRequest {
        CacheRestartRequest {
            generation: self.generation,
            offset: self.offset,
            range_kind: self.range_kind,
        }
    }
}

pub(in crate::backend::ffmpeg::avio::cache) struct SideDownloadError {
    pub(in crate::backend::ffmpeg::avio::cache) start: u64,
    pub(in crate::backend::ffmpeg::avio::cache) end: u64,
    pub(in crate::backend::ffmpeg::avio::cache) range_kind: HttpCacheRangeKind,
    pub(in crate::backend::ffmpeg::avio::cache) message: String,
}

pub(in crate::backend::ffmpeg::avio::cache) struct RetainedCacheRange {
    pub(in crate::backend::ffmpeg::avio::cache) buffer: ByteRingBuffer,
    pub(in crate::backend::ffmpeg::avio::cache) base_offset: u64,
    pub(in crate::backend::ffmpeg::avio::cache) next_offset: u64,
    #[allow(dead_code)]
    pub(in crate::backend::ffmpeg::avio::cache) range_kind: HttpCacheRangeKind,
    pub(in crate::backend::ffmpeg::avio::cache) last_used_generation: u64,
}

pub(in crate::backend::ffmpeg::avio::cache) struct RetainedPlaybackSpliceSource {
    pub(in crate::backend::ffmpeg::avio::cache) range: RetainedCacheRange,
    pub(in crate::backend::ffmpeg::avio::cache) copy_offset: usize,
    pub(in crate::backend::ffmpeg::avio::cache) copy_len: usize,
}

#[derive(Clone, Copy)]
pub(in crate::backend::ffmpeg::avio::cache) struct InputRateSample {
    pub(in crate::backend::ffmpeg::avio::cache) at: Instant,
    pub(in crate::backend::ffmpeg::avio::cache) bytes: usize,
}

#[derive(Clone)]
pub(in crate::backend::ffmpeg::avio::cache) struct HttpCacheConfig {
    pub(in crate::backend::ffmpeg::avio::cache) memory_capacity: usize,
    pub(in crate::backend::ffmpeg::avio::cache) chunk_size: usize,
    pub(in crate::backend::ffmpeg::avio::cache) range_request_bytes: u64,
    pub(in crate::backend::ffmpeg::avio::cache) adaptive_range_request: bool,
    pub(in crate::backend::ffmpeg::avio::cache) continuous_playback_requests: bool,
    pub(in crate::backend::ffmpeg::avio::cache) readahead_seconds: f64,
    pub(in crate::backend::ffmpeg::avio::cache) hysteresis_seconds: f64,
    pub(in crate::backend::ffmpeg::avio::cache) max_readahead_bytes: Option<u64>,
    pub(in crate::backend::ffmpeg::avio::cache) disk_cache_bytes: Option<u64>,
    pub(in crate::backend::ffmpeg::avio::cache) cache_dir: Option<PathBuf>,
    pub(in crate::backend::ffmpeg::avio::cache) unlink_files: CacheUnlinkPolicy,
}

pub(in crate::backend::ffmpeg::avio::cache) struct HttpDiskCache {
    pub(in crate::backend::ffmpeg::avio::cache) storage: BoundedDiskFile,
    pub(in crate::backend::ffmpeg::avio::cache) path: PathBuf,
    pub(in crate::backend::ffmpeg::avio::cache) ranges: Vec<HttpCachedByteRange>,
    pub(in crate::backend::ffmpeg::avio::cache) max_bytes: u64,
    pub(in crate::backend::ffmpeg::avio::cache) access_generation: u64,
    pub(in crate::backend::ffmpeg::avio::cache) unlink_on_drop: bool,
}

pub(in crate::backend::ffmpeg::avio::cache) struct PendingHttpDiskCacheWrite {
    pub(in crate::backend::ffmpeg::avio::cache) storage: BoundedDiskFile,
    pub(in crate::backend::ffmpeg::avio::cache) block: Arc<DiskBlock>,
    pub(in crate::backend::ffmpeg::avio::cache) result: std::io::Result<()>,
}

pub(in crate::backend::ffmpeg::avio::cache) struct HttpCachedByteRange {
    pub(in crate::backend::ffmpeg::avio::cache) block: Arc<DiskBlock>,
    pub(in crate::backend::ffmpeg::avio::cache) start: u64,
    pub(in crate::backend::ffmpeg::avio::cache) end: u64,
    pub(in crate::backend::ffmpeg::avio::cache) last_used_generation: u64,
}
