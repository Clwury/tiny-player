use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
};

use ffmpeg_sys_next as ffi;

use crate::{
    backend::{
        BackendControl, BackendError, BackendEvent, BackendEventKind, BackendLoadRequest,
        DemuxCacheState, PlaybackCacheConfig, PlaybackCacheState, PlaybackSeekMode, Result,
    },
    render_host::{PlaybackSessionId, VideoOutputQueue},
    tracks::PlaybackTrack,
};

use super::{
    DEFAULT_PLAYBACK_VOLUME, FFMPEG_FRAME_COUNT, FfmpegPlaybackInput, FfmpegWorker, ffmpeg_error,
    normalize_playback_volume,
};
use crate::rate::clamp_playback_rate;

fn valid_backend_seconds(seconds: f64) -> Option<f64> {
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

struct ResolvedPlaybackTracks {
    audio: Vec<PlaybackTrack>,
    subtitles: Vec<PlaybackTrack>,
}

impl ResolvedPlaybackTracks {
    fn validate_selection(&self, selected: &mut crate::PlaybackTrackSelection) -> Result<()> {
        if let Some(index) = selected.audio_stream_index
            && !self.audio.iter().any(|track| track.stream_index == index)
        {
            return Err(BackendError::Ffmpeg(format!(
                "当前媒体不存在音频轨道 {index}"
            )));
        }
        if selected.subtitle_external_url.is_none()
            && let Some(index) = selected.subtitle_stream_index
        {
            let track = self
                .subtitles
                .iter()
                .find(|track| track.stream_index == index)
                .ok_or_else(|| BackendError::Ffmpeg(format!("当前媒体不存在字幕轨道 {index}")))?;
            selected.set_subtitle_track(Some(track));
        }
        Ok(())
    }
}

pub struct FfmpegBackend {
    pub(super) video_output_queue: VideoOutputQueue,
    pub(super) event_tx: Sender<BackendEvent>,
    pub(super) event_rx: Receiver<BackendEvent>,
    pub(super) worker: Option<FfmpegWorker>,
    pub(super) current_url: Option<String>,
    pub(super) current_request: Option<BackendLoadRequest>,
    resolved_tracks: Option<ResolvedPlaybackTracks>,
    pub(super) current_session_id: PlaybackSessionId,
    subtitle_off_session: Option<PlaybackSessionId>,
    pub(super) loaded: bool,
    pub(super) user_paused: bool,
    pub(super) paused: bool,
    pub(super) volume: f32,
    pub(super) playback_rate: f64,
    pub(super) cache_config: PlaybackCacheConfig,
    pub(super) cache_state: PlaybackCacheState,
    pub(super) position_seconds: Option<f64>,
    pub(super) duration_seconds: Option<f64>,
}

impl FfmpegBackend {
    pub fn new() -> Result<Self> {
        init_ffmpeg_network()?;

        let video_output_queue = VideoOutputQueue::default();
        let (event_tx, event_rx) = mpsc::channel();

        Ok(Self {
            video_output_queue,
            event_tx,
            event_rx,
            worker: None,
            current_url: None,
            current_request: None,
            resolved_tracks: None,
            current_session_id: PlaybackSessionId::default(),
            subtitle_off_session: None,
            loaded: false,
            user_paused: true,
            paused: true,
            volume: DEFAULT_PLAYBACK_VOLUME,
            playback_rate: 1.0,
            cache_config: PlaybackCacheConfig::default(),
            cache_state: PlaybackCacheState::default(),
            position_seconds: None,
            duration_seconds: None,
        })
    }

    pub fn video_output(&self) -> crate::VideoOutput {
        crate::VideoOutput::new(self.video_output_queue.clone())
    }

    #[allow(dead_code)]
    pub fn load_url(
        &mut self,
        url: &str,
        http_headers: Vec<(String, String)>,
        content_length: Option<u64>,
        selected_tracks: crate::PlaybackTrackSelection,
    ) -> Result<()> {
        let url = url.trim();
        if url.is_empty() {
            return Err(BackendError::EmptyUrl);
        }

        let request = BackendLoadRequest {
            url: url.to_string(),
            http_headers,
            content_length,
            start_position_seconds: 0.0,
            selected_tracks,
            cache_config: self.cache_config.clone(),
        };
        self.start_playback(request)
    }

    fn start_playback(&mut self, mut request: BackendLoadRequest) -> Result<()> {
        let start_position_seconds = request.start_position_seconds.max(0.0);
        request.cache_config = request.cache_config.clone().normalized();
        let session_id = self.advance_session();
        self.video_output_queue.begin_session(session_id);
        self.stop_worker();
        self.current_url = Some(request.url.clone());
        self.current_request = Some(request.clone());
        self.resolved_tracks = None;
        self.loaded = false;
        self.user_paused = false;
        self.paused = true;
        self.cache_config = request.cache_config.clone();
        self.cache_state = PlaybackCacheState::default();
        self.position_seconds = Some(start_position_seconds.max(0.0));
        self.duration_seconds = None;
        FFMPEG_FRAME_COUNT.store(0, Ordering::Relaxed);
        while self.event_rx.try_recv().is_ok() {}
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::CacheStateChanged(self.cache_state.clone()),
        ));

        self.worker = Some(FfmpegWorker::spawn(
            FfmpegPlaybackInput {
                session_id,
                url: request.url,
                http_headers: request.http_headers,
                content_length: request.content_length,
                start_position_seconds,
                selected_tracks: request.selected_tracks,
                cache_config: request.cache_config,
            },
            self.video_output_queue.clone(),
            self.event_tx.clone(),
            self.volume,
            self.playback_rate,
        )?);
        Ok(())
    }

    fn set_track_selection_in_place(
        &mut self,
        mut selected_tracks: crate::PlaybackTrackSelection,
        position_seconds: f64,
    ) -> Result<()> {
        if self.worker.is_none() {
            return Err(BackendError::Ffmpeg(
                "FFmpeg 尚未加载可切换轨道的媒体".to_string(),
            ));
        }

        // Reject stale menu selections before changing the session, VO or AO.
        if let Some(tracks) = &self.resolved_tracks {
            tracks.validate_selection(&mut selected_tracks)?;
        }
        let mut request = self
            .current_request
            .clone()
            .ok_or_else(|| BackendError::Ffmpeg("FFmpeg 尚未加载可切换轨道的媒体".to_string()))?;
        request.selected_tracks = selected_tracks.clone();
        let position_seconds = position_seconds.max(0.0);
        let pause_after_switch = self.user_paused;
        let session_id = self.advance_session();
        // The coordinator commits the VO session after the track seek succeeds.
        if !pause_after_switch {
            self.loaded = false;
        }
        self.paused = true;
        FFMPEG_FRAME_COUNT.store(0, Ordering::Relaxed);
        while self.event_rx.try_recv().is_ok() {}

        let worker = self
            .worker
            .as_ref()
            .expect("worker exists after early return");
        worker.set_track_selection(
            selected_tracks,
            position_seconds,
            session_id,
            pause_after_switch,
        )?;
        self.current_request = Some(request);
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::PositionChanged(position_seconds),
        ));
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::PausedForCacheChanged(false),
        ));
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::CacheBufferingChanged(None),
        ));
        Ok(())
    }

    /// Last frame handed to the presenter consumer for the current request.
    /// A seek advances the worker session before the output queue switches.
    pub fn presented_position_seconds(&self) -> Option<f64> {
        let output = self.video_output_queue.snapshot();
        if output.active_session_id != self.current_session_id {
            return None;
        }
        Some(output.last_presentation?.timeline_nsecs as f64 / 1_000_000_000.0)
    }

    pub fn seek_to(&mut self, position_seconds: f64) -> Result<()> {
        self.seek_to_with_mode(position_seconds, PlaybackSeekMode::Precise)
    }

    pub fn seek_to_with_mode(
        &mut self,
        position_seconds: f64,
        seek_mode: PlaybackSeekMode,
    ) -> Result<()> {
        if self.worker.is_none() {
            return Err(BackendError::Ffmpeg(
                "FFmpeg 尚未加载可跳转的媒体".to_string(),
            ));
        }
        let position_seconds = position_seconds.max(0.0);

        let session_id = self.advance_session();
        // Keep the renderer's current session/frame alive while the playback
        // thread resolves and atomically commits a cached seek. The worker
        // advances the VO session only after the demux reader heads (or the
        // low-level seek request) have committed successfully.
        self.loaded = false;
        self.paused = true;
        FFMPEG_FRAME_COUNT.store(0, Ordering::Relaxed);
        while self.event_rx.try_recv().is_ok() {}
        let worker = self
            .worker
            .as_ref()
            .expect("worker exists after early return");
        worker.seek(position_seconds, seek_mode, session_id)?;
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::PositionChanged(position_seconds),
        ));
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::PausedForCacheChanged(false),
        ));
        let _ = self.event_tx.send(BackendEvent::new(
            session_id,
            BackendEventKind::CacheBufferingChanged(None),
        ));
        Ok(())
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        let Some(worker) = self.worker.as_ref() else {
            return Err(BackendError::Ffmpeg(
                "FFmpeg 尚未加载可控制的媒体".to_string(),
            ));
        };
        worker.set_paused(paused, self.current_session_id)?;
        self.user_paused = paused;
        let effective_paused = worker.is_paused();
        self.paused = effective_paused;
        let _ = self.event_tx.send(BackendEvent::new(
            self.current_session_id,
            BackendEventKind::Pause(effective_paused),
        ));
        Ok(())
    }

    pub fn pause(&mut self) -> Result<()> {
        self.set_paused(true)
    }

    pub fn resume(&mut self) -> Result<()> {
        self.set_paused(false)
    }

    pub fn set_volume(&mut self, volume: f32) -> Result<()> {
        let volume = normalize_playback_volume(volume);
        self.volume = volume;
        if let Some(worker) = self.worker.as_ref() {
            worker.set_volume(volume);
        }
        Ok(())
    }

    pub fn set_playback_rate(&mut self, rate: f64) -> Result<()> {
        let rate = clamp_playback_rate(rate);
        if (rate - self.playback_rate).abs() < f64::EPSILON {
            return Ok(());
        }
        if let Some(worker) = self.worker.as_ref() {
            worker.set_playback_rate(rate)?;
        }
        self.playback_rate = rate;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        let session_id = self.advance_session();
        self.video_output_queue.begin_session(session_id);
        self.stop_worker();
        self.current_url = None;
        self.current_request = None;
        self.resolved_tracks = None;
        self.loaded = false;
        self.user_paused = true;
        self.paused = true;
        self.cache_state = PlaybackCacheState::default();
        self.position_seconds = None;
        self.duration_seconds = None;
        while self.event_rx.try_recv().is_ok() {}
        let _ = self
            .event_tx
            .send(BackendEvent::new(session_id, BackendEventKind::Pause(true)));
        Ok(())
    }

    fn drain_worker_events(&mut self, events: &mut Vec<BackendEvent>) {
        while let Ok(mut event) = self.event_rx.try_recv() {
            if event.session_id != self.current_session_id {
                continue;
            }
            if self.subtitle_off_session == Some(event.session_id) {
                // Off keeps the playback session. An already queued cue or
                // initial track-resolution event must not undo that choice.
                match &mut event.kind {
                    BackendEventKind::SubtitleChanged(Some(_)) => continue,
                    BackendEventKind::PlaybackTracksChanged { selected, .. } => {
                        selected.set_subtitle_track(None);
                    }
                    _ => {}
                }
            }
            let forward_original = !matches!(&event.kind, BackendEventKind::CacheStateChanged(_));
            let cache_update = self.cache_update_for_event(&event);
            match &event.kind {
                BackendEventKind::Pause(paused) => {
                    if !self.cache_state.paused_for_cache {
                        self.user_paused = *paused;
                    }
                    self.paused = self.user_paused || self.cache_state.paused_for_cache;
                }
                BackendEventKind::PausedForCacheChanged(paused_for_cache) => {
                    self.paused = self.user_paused || *paused_for_cache;
                }
                BackendEventKind::PlaybackEnded => {
                    self.paused = true;
                }
                BackendEventKind::PlaybackTracksChanged {
                    audio,
                    subtitles,
                    selected,
                } => {
                    self.resolved_tracks = Some(ResolvedPlaybackTracks {
                        audio: audio.clone(),
                        subtitles: subtitles.clone(),
                    });
                    if let Some(request) = self.current_request.as_mut() {
                        request.selected_tracks = selected.clone();
                    }
                }
                _ => {}
            }
            if forward_original {
                events.push(event);
            }
            if let Some(cache_state) = cache_update {
                events.push(BackendEvent::new(
                    self.current_session_id,
                    BackendEventKind::CacheStateChanged(cache_state),
                ));
            }
        }
    }

    pub fn poll_events(&mut self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        self.drain_worker_events(&mut events);
        if let Some((session_id, size)) = self.video_output_queue.take_size_change() {
            if session_id != self.current_session_id {
                return events;
            }
            // Input metadata is sent before the first frame, but can arrive
            // between the event drain and this size notification. Apply it
            // before PlaybackRestart starts reporting or saves preferences.
            self.drain_worker_events(&mut events);
            if !self.loaded {
                self.loaded = true;
                // Keep this synthetic event consistent with the cache events
                // drained above. The worker's live pause bit can already include
                // a cache transition whose reason has not reached the UI yet.
                // An unexplained Pause(true) would look like a user command.
                let effective_paused = self.user_paused || self.cache_state.paused_for_cache;
                self.paused = effective_paused;
                events.push(BackendEvent::new(
                    session_id,
                    BackendEventKind::PlaybackRestart,
                ));
                events.push(BackendEvent::new(
                    session_id,
                    BackendEventKind::Pause(effective_paused),
                ));
                events.push(BackendEvent::new(
                    session_id,
                    BackendEventKind::Buffering(false),
                ));
            }
            events.push(BackendEvent::new(
                session_id,
                BackendEventKind::VideoSizeChanged(Some(size)),
            ));
        }

        events
    }

    pub fn set_cache_config(&mut self, config: PlaybackCacheConfig) -> Result<()> {
        self.cache_config = config.normalized();
        if let Some(request) = self.current_request.as_mut() {
            request.cache_config = self.cache_config.clone();
        }
        if let Some(worker) = &self.worker {
            worker.set_cache_config(self.current_session_id, self.cache_config.clone())?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn cache_state(&self) -> Option<PlaybackCacheState> {
        Some(self.cache_state.clone())
    }

    fn cache_update_for_event(&mut self, event: &BackendEvent) -> Option<PlaybackCacheState> {
        match &event.kind {
            BackendEventKind::PositionChanged(position) => {
                self.position_seconds = valid_backend_seconds(*position);
                None
            }
            BackendEventKind::DurationChanged(duration) => {
                self.duration_seconds = valid_backend_seconds(*duration);
                None
            }
            BackendEventKind::BufferedChanged(_) => None,
            BackendEventKind::CacheStateChanged(state) => {
                if let Some(byte_state) = state.byte.as_ref()
                    && !demux_state_carries_demux_cache_data(&state.demux)
                {
                    self.cache_state.byte = state.byte.clone();
                    self.cache_state.demux.raw_input_rate = byte_state.raw_input_rate;
                    self.cache_state.demux.byte_level_seeks = self
                        .cache_state
                        .demux
                        .byte_level_seeks
                        .max(byte_state.byte_level_seeks);
                    return Some(self.cache_state.clone());
                }

                let mut state = state.clone();
                if state.demux.native_http_bytes_read.is_none() {
                    state.demux.native_http_bytes_read =
                        self.cache_state.demux.native_http_bytes_read;
                }
                if state.byte.is_none() {
                    state.byte = self.cache_state.byte.clone();
                }
                if let Some(byte_state) = state.byte.as_ref() {
                    state.demux.raw_input_rate = byte_state.raw_input_rate;
                    state.demux.byte_level_seeks = self
                        .cache_state
                        .demux
                        .byte_level_seeks
                        .max(byte_state.byte_level_seeks);
                } else {
                    if state.demux.raw_input_rate.is_none() {
                        state.demux.raw_input_rate = self.cache_state.demux.raw_input_rate;
                    }
                    if state.demux.byte_level_seeks == 0 {
                        state.demux.byte_level_seeks = self.cache_state.demux.byte_level_seeks;
                    }
                }
                self.cache_state = state;
                Some(self.cache_state.clone())
            }
            BackendEventKind::PausedForCacheChanged(paused_for_cache) => {
                self.cache_state.paused_for_cache = *paused_for_cache;
                if !paused_for_cache {
                    self.cache_state.buffering_percent = None;
                }
                Some(self.cache_state.clone())
            }
            BackendEventKind::CacheBufferingChanged(percent) => {
                self.cache_state.buffering_percent = *percent;
                Some(self.cache_state.clone())
            }
            BackendEventKind::PlaybackEnded => {
                self.cache_state.demux.eof = true;
                self.cache_state.demux.idle = true;
                self.cache_state.paused_for_cache = false;
                self.cache_state.buffering_percent = None;
                Some(self.cache_state.clone())
            }
            BackendEventKind::LoadFailed(_) | BackendEventKind::Fatal(_) => {
                self.cache_state = PlaybackCacheState::default();
                self.user_paused = true;
                self.position_seconds = None;
                self.duration_seconds = None;
                Some(self.cache_state.clone())
            }
            _ => None,
        }
    }

    fn advance_session(&mut self) -> PlaybackSessionId {
        self.current_session_id = self.current_session_id.next();
        self.current_session_id
    }

    fn stop_worker(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
    }
}

fn demux_state_carries_demux_cache_data(state: &DemuxCacheState) -> bool {
    state.cache_end.is_some()
        || state.reader_pts.is_some()
        || state.cache_duration.is_some()
        || state.eof
        || state.underrun
        || state.idle
        || state.seeking
        || state.bof_cached
        || state.eof_cached
        || state.total_bytes > 0
        || state.forward_bytes > 0
        || state.file_cache_bytes.is_some()
        || state.cached_seeks > 0
        || state.low_level_seeks > 0
        || state.ts_last.is_some()
        || !state.seekable_ranges.is_empty()
        || !state.streams.is_empty()
        || state.readahead_secs > 0.0
        || state.hysteresis_secs > 0.0
        || state.memory_limit_bytes > 0
        || state.backbuffer_limit_bytes > 0
        || state.cached_range_count > 0
}

impl BackendControl for FfmpegBackend {
    fn load(&mut self, request: BackendLoadRequest) -> Result<()> {
        let BackendLoadRequest {
            url,
            http_headers,
            content_length,
            start_position_seconds,
            selected_tracks,
            cache_config,
        } = request;
        let url = url.trim();
        if url.is_empty() {
            return Err(BackendError::EmptyUrl);
        }
        self.cache_config = cache_config;
        self.start_playback(BackendLoadRequest {
            url: url.to_string(),
            http_headers,
            content_length,
            start_position_seconds,
            selected_tracks,
            cache_config: self.cache_config.clone(),
        })
    }

    fn seek(&mut self, position_seconds: f64) -> Result<()> {
        FfmpegBackend::seek_to(self, position_seconds)
    }

    fn seek_with_mode(&mut self, position_seconds: f64, mode: PlaybackSeekMode) -> Result<()> {
        FfmpegBackend::seek_to_with_mode(self, position_seconds, mode)
    }

    fn pause(&mut self) -> Result<()> {
        FfmpegBackend::pause(self)
    }

    fn resume(&mut self) -> Result<()> {
        FfmpegBackend::resume(self)
    }

    fn stop(&mut self) -> Result<()> {
        FfmpegBackend::stop(self)
    }

    fn set_audio_track(&mut self, track_index: Option<usize>, position_seconds: f64) -> Result<()> {
        if track_index.is_none() {
            let worker = self.worker.as_ref().ok_or_else(|| {
                BackendError::Ffmpeg("FFmpeg 尚未加载可切换轨道的媒体".to_string())
            })?;
            worker.disable_audio()?;
            if let Some(request) = self.current_request.as_mut() {
                request.selected_tracks.audio_stream_index = None;
            }
            return Ok(());
        }
        let mut selected_tracks = self
            .current_request
            .as_ref()
            .map(|request| request.selected_tracks.clone())
            .unwrap_or_default();
        selected_tracks.audio_stream_index = track_index;
        self.set_track_selection_in_place(selected_tracks, position_seconds)
    }

    fn set_subtitle_track(
        &mut self,
        track: Option<PlaybackTrack>,
        position_seconds: f64,
    ) -> Result<()> {
        if track.is_none() {
            let worker = self.worker.as_ref().ok_or_else(|| {
                BackendError::Ffmpeg("FFmpeg 尚未加载可切换轨道的媒体".to_string())
            })?;
            worker.disable_subtitles()?;
            self.subtitle_off_session = Some(self.current_session_id);
            if let Some(request) = self.current_request.as_mut() {
                request.selected_tracks.set_subtitle_track(None);
            }
            return Ok(());
        }
        let mut selected_tracks = self
            .current_request
            .as_ref()
            .map(|request| request.selected_tracks.clone())
            .unwrap_or_default();
        selected_tracks.set_subtitle_track(track.as_ref());
        self.set_track_selection_in_place(selected_tracks, position_seconds)
    }

    fn set_volume(&mut self, volume: f32) -> Result<()> {
        FfmpegBackend::set_volume(self, volume)
    }

    fn set_playback_rate(&mut self, rate: f64) -> Result<()> {
        FfmpegBackend::set_playback_rate(self, rate)
    }

    fn set_cache_config(&mut self, config: PlaybackCacheConfig) -> Result<()> {
        FfmpegBackend::set_cache_config(self, config)
    }

    fn cache_state(&self) -> Option<PlaybackCacheState> {
        FfmpegBackend::cache_state(self)
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        FfmpegBackend::poll_events(self)
    }

    fn video_output(&self) -> crate::VideoOutput {
        FfmpegBackend::video_output(self)
    }
}

impl Drop for FfmpegBackend {
    fn drop(&mut self) {
        // GPU frame destruction must finish before the UI can return from
        // main and the graphics driver's process-exit handlers start running.
        self.stop_worker();
        self.video_output_queue.clear();
    }
}

fn init_ffmpeg_network() -> Result<()> {
    static INITIALIZED: AtomicBool = AtomicBool::new(false);
    if INITIALIZED.load(Ordering::Relaxed) {
        return Ok(());
    }

    let result = unsafe { ffi::avformat_network_init() };
    if result < 0 {
        return Err(BackendError::Ffmpeg(format!(
            "初始化 FFmpeg 网络层失败：{}",
            ffmpeg_error(result)
        )));
    }
    INITIALIZED.store(true, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::PlaybackTrackSelection;
    use crate::backend::ffmpeg::worker::drain_playback_commands;
    use crate::backend::ffmpeg::{AudioOutputLifecycle, FfmpegControl};

    #[test]
    fn presented_position_rejects_old_output_while_a_seek_is_in_flight() {
        let mut backend = FfmpegBackend::new().unwrap();
        let session = backend.advance_session();
        let queue = backend.video_output_queue.clone();
        queue.begin_session(session);
        assert_eq!(backend.presented_position_seconds(), None);
        assert!(queue.record_presentation(queue.presentation_identity(), 5_250_000_000));
        assert_eq!(backend.presented_position_seconds(), Some(5.25));
        let next = backend.advance_session();
        assert!(queue.record_presentation(queue.presentation_identity(), 5_500_000_000));
        assert_eq!(backend.presented_position_seconds(), None);
        queue.begin_session(next);
        assert_eq!(backend.presented_position_seconds(), None);
        assert!(queue.record_presentation(queue.presentation_identity(), 0));
        assert_eq!(backend.presented_position_seconds(), Some(0.0));
    }

    #[test]
    fn stale_track_selection_is_rejected_without_interrupting_playback() {
        for paused in [false, true] {
            let mut backend = FfmpegBackend::new().unwrap();
            let session = backend.current_session_id;
            let control = Arc::new(FfmpegControl::new(session));
            control.set_audio_output_lifecycle(AudioOutputLifecycle::Playing);
            control.set_user_paused(paused);
            let (worker, commands) = FfmpegWorker::command_queue_for_test(Arc::clone(&control));
            backend.worker = Some(worker);
            backend.loaded = true;
            backend.paused = paused;
            backend.user_paused = paused;
            backend.video_output_queue.begin_session(session);
            let selected = PlaybackTrackSelection {
                audio_stream_index: Some(1),
                subtitle_stream_index: Some(2),
                subtitle_codec: Some("hdmv_pgs_subtitle".into()),
                ..Default::default()
            };
            backend.current_request = Some(BackendLoadRequest {
                url: "file:///fixture.mkv".into(),
                http_headers: Vec::new(),
                content_length: None,
                start_position_seconds: 442.4,
                selected_tracks: selected.clone(),
                cache_config: Default::default(),
            });
            backend
                .event_tx
                .send(BackendEvent::new(
                    session,
                    BackendEventKind::PlaybackTracksChanged {
                        audio: vec![PlaybackTrack::new(1, "Audio", false)],
                        subtitles: [2, 3]
                            .into_iter()
                            .map(|index| {
                                PlaybackTrack::new(index, "Chinese", false)
                                    .with_codec(Some("hdmv_pgs_subtitle".into()))
                            })
                            .collect(),
                        selected: selected.clone(),
                    },
                ))
                .unwrap();
            backend.poll_events();
            let before_video = backend.video_output_queue.snapshot();
            let before_audio = control.audio_output_control_snapshot();

            for index in [4, 99] {
                let error = backend
                    .set_subtitle_track(Some(PlaybackTrack::new(index, "French", false)), 442.4)
                    .unwrap_err();
                assert!(error.to_string().contains("当前媒体不存在字幕轨道"));
            }
            assert!(backend.set_audio_track(Some(4), 442.4).is_err());
            assert_eq!(backend.current_session_id, session);
            assert_eq!(
                backend.current_request.as_ref().unwrap().selected_tracks,
                selected
            );
            assert_eq!(backend.video_output_queue.snapshot(), before_video);
            assert_eq!(control.audio_output_control_snapshot(), before_audio);
            assert_eq!(control.seek_generation(), 0);
            assert!(commands.try_recv().is_err());
            assert!(backend.event_rx.try_recv().is_err());
            assert!(backend.loaded);
            assert_eq!(backend.paused, paused);

            backend
                .set_subtitle_track(
                    Some(PlaybackTrack::new(3, "Chinese", false).with_codec(Some("ass".into()))),
                    442.4,
                )
                .unwrap();
            let pending = drain_playback_commands(&commands, &control)
                .pending_track_selection
                .unwrap();
            assert_eq!(pending.selected_tracks.subtitle_stream_index, Some(3));
            assert_eq!(
                pending.selected_tracks.subtitle_codec.as_deref(),
                Some("hdmv_pgs_subtitle")
            );
            assert_eq!(backend.video_output_queue.snapshot(), before_video);

            // External subtitles need not appear in the embedded stream catalog.
            backend
                .set_subtitle_track(
                    Some(
                        PlaybackTrack::new(4, "External", true)
                            .with_external_url(Some("file:///subtitle.srt".into())),
                    ),
                    442.4,
                )
                .unwrap();
        }
    }
}
