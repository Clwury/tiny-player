use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    os::raw::c_int,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize},
        mpsc::Sender,
    },
    thread::JoinHandle,
    time::Instant,
};

use crate::{
    backend::{
        BackendEvent, BackendEventKind, CacheUnlinkPolicy, DemuxCacheState, PlaybackCacheConfig,
        PlaybackCacheMode, PlaybackCacheState, PlaybackCacheTimeRange, PlaybackSeekMode,
        StreamCacheKind, StreamCacheState,
    },
    render_host::PlaybackSessionId,
};

#[cfg(test)]
pub(in crate::backend::ffmpeg::playback_loop::demux_cache) use super::DEMUX_PACKET_CACHE_MEMORY_BYTES;
use super::{
    AvPacket, AvPacketReadDiagnostic, AvPacketStorageKind, BufferedReporter,
    DEFAULT_VIDEO_FRAME_DURATION_NSECS, DEMUX_CACHE_LOCK_TIMING_LOG_AFTER,
    DEMUX_PACKET_CACHE_PREFETCH_PAUSE_LOG_AFTER, DEMUX_PACKET_CACHE_PREFETCH_PAUSE_LOG_INTERVAL,
    DEMUX_PACKET_CACHE_STALL_LOG_AFTER, DEMUX_PACKET_CACHE_STALL_LOG_INTERVAL,
    DEMUX_PACKET_CACHE_WAIT_INTERVAL, FfmpegControl, FormatContext, StreamInfo, TimestampMapper,
    VideoRecoveryPointKind, audio_codec_requires_recovery_point, duration_nsecs, ffmpeg_error,
    nsecs_to_seconds, optional_buffered_value_changed, packet_duration_nsecs,
    packet_is_audio_recovery_point, packet_is_video_seek_point, packet_video_recovery_point_kind,
    playback_buffered_near_duration, seconds_to_nsecs, timestamp_to_nsecs,
    video_cached_seek_preroll_nsecs,
};

#[path = "demux_cache/cache.rs"]
mod cache;
#[path = "demux_cache/model.rs"]
mod model;
#[path = "demux_cache/policy.rs"]
mod policy;
#[path = "demux_cache/runtime.rs"]
mod runtime;
#[path = "demux_cache/shared.rs"]
mod shared;
#[path = "demux_cache/state.rs"]
mod state;
#[path = "demux_cache/storage.rs"]
mod storage;
#[path = "demux_cache/telemetry.rs"]
mod telemetry;

use model::CachedDemuxPacketPayload;
#[cfg(test)]
use model::CachedDemuxPacketRecovery;
use model::{
    ArchivedStreamPruneCandidate, CachePauseRefresh, CacheStateEmit, CachedDemuxPacket,
    CachedSeekMiss, CachedSeekMissReason, DemuxCacheLockWait, DemuxCacheReportSnapshot,
    DemuxCachedRange, DemuxCachedSeekHit, DemuxCachedSeekPlan, DemuxInputRateSample,
    DemuxPacketAppendOutcome, DemuxPacketAppendTiming, DemuxPacketCacheThreadInput,
    DemuxPacketRangeView, DemuxPacketReadSource, DemuxPacketTimeline, DemuxPacketTrimOutcome,
    DemuxSeekRequest, DemuxSelectedStreams, DemuxStreamReaderRealignResult,
    InternalPacketTimestampHole, PacketId, PreparedSeekableRangeReport, RangeId,
    SeekableRangeValidationStats, SeekableTimelineSummary, StreamCacheRangeState,
    StreamForwardState, StreamForwardWindow, StreamRangeBoundary, StreamResumePosition,
    ordered_duration_seconds,
};
pub(super) use model::{
    DemuxCachedSeekInfo, DemuxPacketCacheInput, DemuxReadResult, DemuxSeekResult,
};
use policy::*;
use runtime::run_demux_packet_cache;
use storage::{
    DemuxPacketDiskCache, demux_packet_disk_cache_enabled, read_demux_packet_disk_payload,
};
pub(in crate::backend::ffmpeg) use telemetry::DemuxReaderWatermark;
use telemetry::{
    DemuxPacketCacheMonitorSnapshot, demux_cache_blocked_on, log_demux_packet_append_timing,
};
pub(super) use telemetry::{
    DemuxPacketCacheReadTiming, DemuxPacketQueueSnapshot, DemuxStreamPacketQueueSnapshot,
};

pub(super) struct DemuxPacketCache {
    shared: Arc<DemuxPacketCacheShared>,
    // StreamInfo borrows AVStreams from this input. Retain a stopped worker's
    // input in the join result until the cache is released: decoder startup
    // and track queries may still use its stream parameters after demux stops.
    handle: Option<JoinHandle<FormatContext>>,
}

struct DemuxPacketCacheShared {
    state: Mutex<DemuxPacketCacheState>,
    monitor_snapshot: Mutex<DemuxPacketCacheMonitorSnapshot>,
    ready: Condvar,
    control: Arc<FfmpegControl>,
    event_tx: Sender<BackendEvent>,
    clock_start: Instant,
    demux_read_started_nanos: AtomicU64,
    // AVIO bytes_read is a nonnegative i64, so u64::MAX means unavailable.
    native_http_bytes_read: AtomicU64,
    last_would_block_diag_nanos: AtomicU64,
    last_recovery_demand_diag_nanos: AtomicU64,
    consumer_waiting_readers: AtomicUsize,
    consumer_lock_pressure_until_nanos: AtomicU64,
    playback_recovery_critical: AtomicBool,
    playback_recovery_demand: AtomicU8,
    disk_worker_started: AtomicBool,
}

struct DemuxPacketCacheState {
    packets: HashMap<PacketId, CachedDemuxPacket>,
    ranges: BTreeMap<RangeId, DemuxCachedRange>,
    disk_cache: Option<Arc<DemuxPacketDiskCache>>,
    disk_cache_writable: bool,
    disk_write_blocked: bool,
    disk_config_generation: u64,
    pending_disk_config: Option<PlaybackCacheConfig>,
    disk_budget_bytes: usize,
    resident_bytes: usize,
    disk_read_requests: BTreeSet<PacketId>,
    disk_write_requests: BTreeSet<PacketId>,
    disk_hot_packets: BTreeSet<PacketId>,
    disk_packets: BTreeSet<PacketId>,
    disk_restore_requests: BTreeSet<PacketId>,
    disk_worker_active: bool,
    disk_cached_bytes: usize,
    read_index: usize,
    consumed_packet_ids: HashSet<PacketId>,
    reader_heads: BTreeMap<c_int, PacketId>,
    reader_head_positions: BTreeMap<c_int, usize>,
    reader_head_generations: BTreeMap<c_int, u64>,
    // Diagnostic-only history; packet selection never reads these fields.
    last_packet_reads: BTreeMap<c_int, DemuxPacketCacheLastRead>,
    next_packet_read_sequence: u64,
    #[cfg(test)]
    reader_tracking_full_refresh_count: u64,
    forward_streams: BTreeMap<c_int, StreamForwardState>,
    reader_forward_bytes: usize,
    read_range_id: RangeId,
    append_range_id: RangeId,
    next_range_id: RangeId,
    next_packet_id: PacketId,
    timeline_anchor_stream_index: c_int,
    stream_kinds: BTreeMap<c_int, StreamCacheKind>,
    selected_streams: DemuxSelectedStreams,
    cached_seek_preroll_nsecs: u64,
    failed_cached_seek_ranges: HashMap<RangeId, DemuxCachedSeekInfo>,
    rejected_cached_seek_ranges: HashMap<RangeId, CachedSeekMiss>,
    memory_limit_bytes: usize,
    backbuffer_limit_bytes: usize,
    donate_backbuffer: bool,
    readahead_nsecs: u64,
    configured_hysteresis_nsecs: u64,
    automatic_hysteresis: bool,
    hysteresis_nsecs: u64,
    max_cached_ranges: usize,
    hysteresis_active: bool,
    cache_pause_enabled: bool,
    cache_pause_initial: bool,
    cache_pause_wait_nsecs: u64,
    cache_buffering_percent: Option<u8>,
    cached_bytes: usize,
    append_maintenance_packets: usize,
    append_trim_pressure_packets: usize,
    append_trim_active: bool,
    append_trim_pending: bool,
    read_trim_pressure_packets: usize,
    reader_nsecs: u64,
    exact_seek_target_nsecs: u64,
    session_id: PlaybackSessionId,
    seek_request: Option<DemuxSeekRequest>,
    // Survives the worker taking seek_request and reading through overlap.
    // The target is the end of the contiguous cached interval, not the playhead.
    resume_target: Option<(RangeId, u64)>,
    demux_position_detached: bool,
    refreshing_streams: BTreeMap<c_int, StreamResumePosition>,
    low_level_append_guard_target_nsecs: Option<u64>,
    low_level_append_blocked_packet_generations: HashMap<PacketId, u64>,
    seeking: bool,
    demux_ts_nsecs: Option<u64>,
    cached_seeks: u64,
    low_level_seeks: u64,
    input_rate_samples: VecDeque<DemuxInputRateSample>,
    last_reported_buffered_until: Option<Option<f64>>,
    last_cache_state_emit_at: Option<Instant>,
    last_emitted_seekable_ranges: Option<Vec<PlaybackCacheTimeRange>>,
    last_emitted_demux_cache_state: Option<DemuxCacheState>,
    prepared_seekable_report: RefCell<Option<PreparedSeekableRangeReport>>,
    last_seekable_summary_prepare_at: RefCell<Option<Instant>>,
    seekability_revision: u64,
    last_emitted_seekability_revision: Option<u64>,
    cache_state_emit_dirty: bool,
    // Advances only when AVFormatContext must move or stop reading. Cached seeks
    // advance `generation` to fence reader heads, but must not invalidate an
    // in-flight av_read_frame result from the still-linear demux input.
    // The AVIO reader checks this without taking the packet-cache lock.
    demux_input_generation: Arc<AtomicU64>,
    generation: u64,
    producer_recovery_error: Option<String>,
    producer_recovery_consecutive_errors: u32,
    error: Option<String>,
    shutdown: bool,
}

#[derive(Clone, Copy)]
struct DemuxPacketCacheLastRead {
    generation: u64,
    packet_id: PacketId,
    expected_next_packet_id: Option<PacketId>,
}

#[cfg(test)]
#[path = "demux_cache/tests.rs"]
mod tests;
