//! Blocking source resolution through the playback port. No GPUI or account IO
//! reaches the controller; the result is committed before page event assembly.
use super::model::{QueueSwitchCommand, ResolvedQueuePlayback};
use crate::media::gateway::PlaybackSourceGateway;
use crate::media::{
    PlaybackLanguagePreferences, PlaybackTrackPreferenceKey, SavedTrackChoices,
    playback_audio_tracks_for_source, preferred_playback_track_selection,
};
use crate::player::playback_initial_position_seconds;
use anyhow::{Result, anyhow};

pub(in crate::player) fn preference_key(
    command: &QueueSwitchCommand,
) -> Option<PlaybackTrackPreferenceKey> {
    let item = command.queue.current()?;
    let source = command.source()?;
    Some(PlaybackTrackPreferenceKey {
        item_id: source.playback_item_id(&item.item_id).into(),
        media_source_id: source.playback_source_id()?.into(),
    })
}

pub(in crate::player) fn resolve(
    gateway: &dyn PlaybackSourceGateway,
    command: &QueueSwitchCommand,
    languages: PlaybackLanguagePreferences,
    saved_tracks: SavedTrackChoices,
) -> Result<ResolvedQueuePlayback> {
    let item = command
        .queue
        .current()
        .ok_or_else(|| anyhow!("目标单集不存在"))?;
    let source = command
        .source()
        .ok_or_else(|| anyhow!("目标单集没有可用视频源"))?;
    let key = preference_key(command).ok_or_else(|| anyhow!("目标单集视频源缺少 ID"))?;
    let mut resolved = gateway.resolve_source(&key.item_id, &key.media_source_id)?;
    let audio_tracks = playback_audio_tracks_for_source(source);
    let subtitle_tracks = gateway.subtitle_tracks(source, &resolved);
    let mut selected_tracks =
        preferred_playback_track_selection(source, &subtitle_tracks, languages);
    saved_tracks.apply(&audio_tracks, &subtitle_tracks, &mut selected_tracks);
    resolved.play_session_id = resolved.play_session_id.filter(|id| !id.trim().is_empty());
    Ok(ResolvedQueuePlayback {
        source: resolved,
        title: item.title.clone(),
        audio_tracks,
        subtitle_tracks,
        selected_tracks,
        track_preference_key: key,
        initial_position_seconds: playback_initial_position_seconds(
            item.playback_position_ticks,
            item.run_time_ticks,
        ),
        run_time_ticks: item.run_time_ticks,
    })
}
