use super::controller::{DetailRequest, DetailResponse};
use crate::{effects::DetailResource, home::gateway::HomeGateway};

pub(super) fn run_detail(
    gateway: &(impl HomeGateway + ?Sized),
    request: &DetailRequest,
) -> anyhow::Result<DetailResponse> {
    let id = &request.item_id;
    match request.resource {
        DetailResource::Item => gateway
            .media_item(id)
            .map(Box::new)
            .map(DetailResponse::Item),
        DetailResource::Similar => gateway.similar_items(id).map(DetailResponse::Similar),
        DetailResource::Seasons => gateway.show_seasons(id).map(DetailResponse::Seasons),
        DetailResource::NextUp => gateway.show_next_up(id).map(DetailResponse::NextUp),
        DetailResource::Episodes => gateway
            .show_episodes(id, request.season_id.as_deref())
            .map(DetailResponse::Episodes),
        // Query the original playable item, without a MediaSourceId filter.
        DetailResource::ResumeSources => gateway
            .playback_media_sources(id)
            .map(DetailResponse::ResumeSources),
    }
}

use super::playback::{DetailPlaybackCommand, SelectedPlayback, playback_queue};
use crate::{
    home::detail::model::SeriesDetailModel,
    media::{
        PlaybackLanguagePreferences, PlaybackTrack, PlaybackTrackExt, SavedTrackChoices,
        gateway::{PlaybackSourceGateway, ResolvedPlayback},
    },
};

pub(super) fn run_playback(
    gateway: &(impl PlaybackSourceGateway + ?Sized),
    command: &mut DetailPlaybackCommand,
) -> anyhow::Result<ResolvedPlayback> {
    let selected = &mut command.selected;
    let playback = gateway.resolve_source(&selected.item_id, &selected.media_source_id)?;
    // PlaybackInfo may have refreshed the session or resolved a grouped item.
    // Bind transport URLs only now, keeping the user's stream choice intact.
    let source = selected
        .queue
        .current()
        .and_then(|item| {
            item.media_sources.iter().find(|source| {
                source.id.as_deref().map(str::trim) == Some(selected.media_source_id.as_str())
            })
        })
        .ok_or_else(|| anyhow::anyhow!("请选择视频源"))?;
    selected.subtitle_tracks = gateway.subtitle_tracks(source, &playback);
    if let Some(index) = selected.selected_tracks.subtitle_stream_index {
        let track = selected
            .subtitle_tracks
            .iter()
            .find(|track| track.stream_index == index);
        selected.selected_tracks.set_subtitle_track(track);
    }
    Ok(playback)
}

pub(super) fn selected_playback(
    detail: &SeriesDetailModel,
    languages: PlaybackLanguagePreferences,
    saved_tracks: &SavedTrackChoices,
) -> Result<SelectedPlayback, String> {
    let item = detail
        .selected_playback_item()
        .ok_or_else(|| "请选择要播放的媒体".to_string())?;
    let source = detail
        .selected_media_source()
        .ok_or_else(|| "请选择视频源".to_string())?;
    let media_source_id = source
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "所选视频源缺少 ID，无法获取播放地址".to_string())?
        .to_string();
    let title = if detail.is_movie() {
        item.name.clone()
    } else {
        let series_name = detail
            .item
            .as_ref()
            .map(|item| item.name.clone())
            .unwrap_or_else(|| detail.title.clone());
        format!("{series_name} {}", item.episode_label())
    };

    let audio_tracks = crate::media::playback_audio_tracks_for_source(source);
    let item_id = source.playback_item_id(&item.id);
    let subtitle_tracks = source
        .subtitle_streams()
        .into_iter()
        .enumerate()
        .filter_map(|(index, stream)| PlaybackTrack::from_subtitle_stream(stream, index))
        .collect::<Vec<_>>();
    let mut selected_tracks =
        crate::media::preferred_playback_track_selection(source, &subtitle_tracks, languages);
    saved_tracks.apply(&audio_tracks, &subtitle_tracks, &mut selected_tracks);
    let remember_subtitle_on_start = detail
        .pending_subtitle_choice()
        .is_some_and(|choice| choice.resolve(&subtitle_tracks).is_some());
    let playback_position_ticks = detail.playback_position_ticks();
    let mut queue = playback_queue(detail, item, &title);
    if let Some(current) = queue.items.get_mut(queue.current_index) {
        current.playback_position_ticks = playback_position_ticks;
        current.media_sources = detail.selected_media_sources().unwrap_or_default().to_vec();
    }

    if !detail.is_movie()
        && let Some(manual_id) = detail.manual_source_id()
        && source.id.as_deref() == Some(manual_id)
    {
        queue.follow_manual_video_profile(source);
    }

    Ok(SelectedPlayback {
        detail_id: detail.series_id.clone(),
        list_item_id: item.id.clone(),
        item_id: item_id.to_string(),
        media_source_id,
        title: title.into(),
        audio_tracks,
        subtitle_tracks,
        selected_tracks,
        remember_subtitle_on_start,
        run_time_ticks: item.run_time_ticks,
        playback_position_ticks,
        queue,
    })
}
