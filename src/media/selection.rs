//! Deterministic source and stream selection, independent of GPUI and IO.
use crate::emby::MediaSource;
use crate::media::{PlaybackTrackExt, video_version::VideoVersion};
use tiny_playback::{PlaybackTrack, PlaybackTrackSelection};

pub(crate) enum SourceSelection<'a> {
    Detail {
        manual: Option<&'a VideoVersion>,
    },
    Resume {
        manual: Option<&'a VideoVersion>,
        history: Option<&'a VideoVersion>,
    },
    Queue,
}

impl SourceSelection<'_> {
    pub(crate) fn index(&self, sources: &[MediaSource]) -> Option<usize> {
        // Resume preserves PlaybackInfo order when the version matcher misses.
        // The resume item ID alone doesn't identify a grouped version.
        match self {
            Self::Resume { manual, history } => {
                return manual
                    .and_then(|v| v.find_source(sources))
                    .or_else(|| history.and_then(|v| v.find_source(sources)))
                    .or_else(|| (!sources.is_empty()).then_some(0));
            }
            Self::Detail {
                manual: Some(version),
            } if let Some(index) = version.find_source(sources) => return Some(index),
            _ => {}
        }
        // Detail indices refer to the full picker list. A queue has no picker
        // and must skip entries that cannot be resolved by the gateway.
        let mut first = None;
        let mut default_video = None;
        for (index, source) in sources.iter().enumerate() {
            if matches!(self, Self::Queue) && source.playback_source_id().is_none() {
                continue;
            }
            if source.is_default_source() {
                return Some(index);
            }
            first.get_or_insert(index);
            if default_video.is_none() && source.has_default_video_stream() {
                default_video = Some(index);
            }
        }
        default_video.or(first)
    }
}

pub(crate) fn preferred_playback_media_source(sources: &[MediaSource]) -> Option<&MediaSource> {
    sources.get(SourceSelection::Queue.index(sources)?)
}

pub(crate) fn playback_audio_tracks_for_source(
    source: &crate::emby::MediaSource,
) -> Vec<PlaybackTrack> {
    source
        .audio_streams()
        .into_iter()
        .enumerate()
        .filter_map(|(index, stream)| PlaybackTrack::from_audio_stream(stream, index))
        .collect()
}

pub(crate) fn preferred_playback_track_selection(
    source: &crate::emby::MediaSource,
    subtitle_tracks: &[PlaybackTrack],
    languages: crate::media::PlaybackLanguagePreferences,
) -> PlaybackTrackSelection {
    let default_audio_stream_index = source.audio_streams().into_iter().find_map(|stream| {
        stream
            .index
            .and_then(|index| usize::try_from(index).ok())
            .filter(|_| stream.is_default.unwrap_or(false))
    });
    let audio_stream_index = languages
        .audio
        .matching_audio_stream_index(source)
        .or(default_audio_stream_index)
        .or_else(|| {
            source
                .audio_streams()
                .into_iter()
                .find_map(|stream| stream.index.and_then(|index| usize::try_from(index).ok()))
        });
    let selected_subtitle = languages
        .subtitle
        .preferred_subtitle_stream_position(source)
        .and_then(|position| {
            playback_subtitle_track_at_position(source, subtitle_tracks, position)
        });

    let mut selection = PlaybackTrackSelection {
        audio_stream_index,
        default_audio_stream_index,
        ..Default::default()
    };
    selection.set_subtitle_track(selected_subtitle);
    selection
}

pub(crate) fn playback_subtitle_track_at_position<'a>(
    source: &crate::emby::MediaSource,
    subtitle_tracks: &'a [PlaybackTrack],
    position: usize,
) -> Option<&'a PlaybackTrack> {
    let stream_index = source
        .subtitle_streams()
        .get(position)?
        .index
        .and_then(|index| usize::try_from(index).ok())?;
    subtitle_tracks
        .iter()
        .find(|track| track.stream_index == stream_index)
}
