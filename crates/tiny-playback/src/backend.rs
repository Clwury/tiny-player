mod events;
mod ffmpeg;
#[cfg(target_os = "macos")]
pub(crate) use ffmpeg::{VideoToolboxDownload, hdr_bgra, sdr_matrix};

use crate::VideoOutput;

use super::tracks::{PlaybackTrack, PlaybackTrackSelection};
#[allow(unused_imports)]
pub use events::{
    BackendDiagnostic, BackendError, BackendEvent, BackendEventKind, BackendSubtitleBitmap,
    BackendSubtitleCue, ByteCacheState, CacheStorageState, CacheUnlinkPolicy, DemuxCacheState,
    PlaybackAudioInfo, PlaybackCacheByteRange, PlaybackCacheConfig, PlaybackCacheMode,
    PlaybackCacheState, PlaybackCacheTimeRange, PlaybackFileInfo, PlaybackSeekableCacheMode,
    PlaybackVideoInfo, Result, StreamCacheKind, StreamCacheState,
};
pub use ffmpeg::FfmpegBackend;

#[derive(Clone, Debug, PartialEq)]
pub struct BackendLoadRequest {
    pub url: String,
    pub http_headers: Vec<(String, String)>,
    pub content_length: Option<u64>,
    pub start_position_seconds: f64,
    pub selected_tracks: PlaybackTrackSelection,
    pub cache_config: PlaybackCacheConfig,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackSeekMode {
    #[default]
    Precise,
    Fast,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BackendCommand {
    Load(BackendLoadRequest),
    Seek {
        position_seconds: f64,
        mode: PlaybackSeekMode,
    },
    Pause,
    Resume,
    #[allow(dead_code)]
    Stop,
    #[allow(dead_code)]
    SetAudioTrack {
        track_index: Option<usize>,
        position_seconds: f64,
    },
    #[allow(dead_code)]
    SetSubtitleTrack {
        track: Option<PlaybackTrack>,
        position_seconds: f64,
    },
    SetVolume {
        volume: f32,
    },
    #[allow(dead_code)]
    SetCacheConfig(PlaybackCacheConfig),
    SetPlaybackRate {
        rate: f64,
    },
}

pub trait BackendControl {
    fn load(&mut self, request: BackendLoadRequest) -> Result<()>;
    fn seek(&mut self, position_seconds: f64) -> Result<()>;
    fn seek_with_mode(&mut self, position_seconds: f64, _mode: PlaybackSeekMode) -> Result<()> {
        self.seek(position_seconds)
    }
    fn pause(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
    #[allow(dead_code)]
    fn stop(&mut self) -> Result<()>;
    fn set_audio_track(
        &mut self,
        _track_index: Option<usize>,
        _position_seconds: f64,
    ) -> Result<()> {
        Err(BackendError::UnsupportedCommand("切换音轨"))
    }
    fn set_subtitle_track(
        &mut self,
        _track: Option<PlaybackTrack>,
        _position_seconds: f64,
    ) -> Result<()> {
        Err(BackendError::UnsupportedCommand("切换字幕轨"))
    }
    fn set_volume(&mut self, _volume: f32) -> Result<()> {
        Err(BackendError::UnsupportedCommand("调整音量"))
    }
    fn set_playback_rate(&mut self, _rate: f64) -> Result<()> {
        Err(BackendError::UnsupportedCommand("调整播放速度"))
    }
    fn set_cache_config(&mut self, _config: PlaybackCacheConfig) -> Result<()> {
        Err(BackendError::UnsupportedCommand("调整缓存设置"))
    }
    #[allow(dead_code)]
    fn cache_state(&self) -> Option<PlaybackCacheState> {
        None
    }
    fn poll_events(&mut self) -> Vec<BackendEvent>;
    fn video_output(&self) -> VideoOutput;

    fn command(&mut self, command: BackendCommand) -> Result<()> {
        match command {
            BackendCommand::Load(request) => self.load(request),
            BackendCommand::Seek {
                position_seconds,
                mode,
            } => self.seek_with_mode(position_seconds, mode),
            BackendCommand::Pause => self.pause(),
            BackendCommand::Resume => self.resume(),
            BackendCommand::Stop => self.stop(),
            BackendCommand::SetAudioTrack {
                track_index,
                position_seconds,
            } => self.set_audio_track(track_index, position_seconds),
            BackendCommand::SetSubtitleTrack {
                track,
                position_seconds,
            } => self.set_subtitle_track(track, position_seconds),
            BackendCommand::SetVolume { volume } => self.set_volume(volume),
            BackendCommand::SetCacheConfig(config) => self.set_cache_config(config),
            BackendCommand::SetPlaybackRate { rate } => self.set_playback_rate(rate),
        }
    }
}
