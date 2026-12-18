//! Playback engine shared by the application's playback page and settings.
//!
//! This crate owns decoding, caching, audio, scheduling and video rendering.
//! Outputs include owned BGRA pixels, CoreVideo buffers and leased DMA-BUF or
//! Win32 textures. The caller owns window integration, Emby and preferences.
//! Native frames, GPU resources and playback queues are private implementation
//! details; [`VideoOutput`] only connects a backend to a [`VideoPresenter`].
//!
//! Internal rendering modules and native frame types are not an integration API:
//! ```compile_fail
//! use tiny_playback::render_host::DecodedFrame;
//! ```
//! ```compile_fail
//! use tiny_playback::FfmpegFrameRef;
//! ```

#![deny(private_interfaces, private_bounds, unnameable_types)]

mod backend;
mod bitmap;
#[cfg(target_os = "linux")]
mod dma_buf_output;
#[cfg(target_os = "linux")]
pub use dma_buf_output::{DmaBufDescriptor, DmaBufFrame, DmaBufOutput, DmaBufTarget};
mod dovi;
// macOS only needs profile detection until HDR mapping is available.
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod ffmpeg_dovi;
#[cfg(not(target_os = "macos"))]
mod ffmpeg_vulkan;
mod hardware_decode;
#[cfg(not(target_os = "macos"))]
mod libplacebo;
mod rate;
mod render_host;
#[cfg(test)]
mod test_logging;
mod tracks;
mod video_presenter;
mod volume;
#[cfg(target_os = "windows")]
mod win32_output;
#[cfg(target_os = "windows")]
pub use win32_output::{Win32Allocation, Win32Frame, Win32Output, Win32Target};

pub use backend::{
    BackendCommand, BackendControl, BackendDiagnostic, BackendError, BackendEvent,
    BackendEventKind, BackendLoadRequest, BackendSubtitleBitmap, BackendSubtitleCue,
    ByteCacheState, CacheStorageState, CacheUnlinkPolicy, DemuxCacheState, FfmpegBackend,
    PlaybackAudioInfo, PlaybackCacheByteRange, PlaybackCacheConfig, PlaybackCacheMode,
    PlaybackCacheState, PlaybackCacheTimeRange, PlaybackFileInfo, PlaybackSeekMode,
    PlaybackSeekableCacheMode, PlaybackVideoInfo, Result, StreamCacheKind, StreamCacheState,
};
pub use bitmap::{BgraImage, SharedBgraImage};
pub use hardware_decode::{HardwareDecodeBackend, HardwareDecodeMode};
pub use rate::{MAX_PLAYBACK_RATE, MIN_PLAYBACK_RATE, PlaybackRateChange, clamp_playback_rate};
pub use render_host::frame::{PlaybackSessionId, RenderSize};
pub use tracks::{PlaybackTrack, PlaybackTrackKind, PlaybackTrackSelection};
#[cfg(target_os = "macos")]
pub use video_presenter::CoreVideoFrame;
pub use video_presenter::{
    PresentedFrame, VideoDestination, VideoOutput, VideoOutputStats, VideoPresenter,
    VideoPresenterSnapshot,
};
pub use volume::{PlaybackVolumeSettings, clamp_playback_volume};
