use super::PlaybackQueue;
use crate::emby::MediaSource;

impl PlaybackQueue {
    /// Scope the choice to this request. The detail picker keeps its full list.
    /// Every episode is matched against the original choice, so a fallback for
    /// one episode never becomes the preference for the next one.
    pub(crate) fn follow_manual_video_profile(&mut self, selected: &MediaSource) {
        let Some(current) = self.current() else {
            return;
        };
        let Some(series) = current.series_id.clone().filter(|id| !id.trim().is_empty()) else {
            return;
        };
        let Some(profile) = VideoProfile::read(selected) else {
            return;
        };
        let sources = &current.media_sources;
        if sources.len() < 2 || self.items.len() < 2 {
            return;
        }
        let Some(index) = profile.unique_index(sources) else {
            return;
        };
        if sources[index].id != selected.id {
            return;
        }

        for item in &mut self.items {
            let versions = &mut item.media_sources;
            if item.series_id.as_ref() == Some(&series)
                && versions.len() > 1
                && let Some(index) = profile.unique_index(versions)
            {
                // Keep the target episode's complete source, including its own
                // physical item ID, tracks and subtitle delivery metadata.
                versions.swap(0, index);
                versions.truncate(1);
            }
        }
    }
}

// Cross-episode matching uses explicit stream metadata only. Item IDs,
// filenames and track numbers are not stable across episode boundaries.
struct VideoProfile<'a> {
    width: u32,
    height: u32,
    codec: &'a str,
    range: &'a str,
}

impl<'a> VideoProfile<'a> {
    fn read(source: &'a MediaSource) -> Option<Self> {
        let mut video = source
            .media_streams
            .as_deref()?
            .iter()
            .filter(|s| s.is_video());
        let stream = video.next()?;
        if video.next().is_some() {
            return None;
        }
        let known = |value: &&str| !value.is_empty() && !value.eq_ignore_ascii_case("unknown");
        Some(Self {
            width: stream.width.filter(|n| *n > 0)?,
            height: stream.height.filter(|n| *n > 0)?,
            codec: stream.codec.as_deref().map(str::trim).filter(known)?,
            range: stream.video_range.as_deref().map(str::trim).filter(known)?,
        })
    }

    fn unique_index(&self, sources: &[MediaSource]) -> Option<usize> {
        let mut found = None;
        for (index, source) in sources.iter().enumerate() {
            if source.id.as_deref().is_none_or(|s| s.trim().is_empty()) {
                continue;
            }
            // An unidentified alternative might be another copy of the same profile.
            let candidate = VideoProfile::read(source)?;
            if self.width == candidate.width
                && self.height == candidate.height
                && self.codec.eq_ignore_ascii_case(candidate.codec)
                && self.range.eq_ignore_ascii_case(candidate.range)
            {
                if found.is_some() {
                    return None;
                }
                found = Some(index);
            }
        }
        let index = found?;
        let id = sources[index].id.as_deref()?.trim();
        let unique = sources
            .iter()
            .filter(|s| s.id.as_deref().map(str::trim) == Some(id))
            .count()
            == 1;
        unique.then_some(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, range: &str) -> MediaSource {
        serde_json::from_value(serde_json::json!({"Id":id,"MediaStreams":[{
            "Type":"Video", "Width":3840, "Height":2160, "Codec":"HEVC", "VideoRange":range
        }]}))
        .unwrap()
    }

    #[test]
    fn require_a_single_identifiable_version_independent_of_list_order() {
        let original = source("original", "HDR10");
        let profile = VideoProfile::read(&original).unwrap();
        let mut versions = [source("s", "SDR"), source("h", "hdr10")];
        assert_eq!(profile.unique_index(&versions), Some(1));
        versions.reverse();
        assert_eq!(profile.unique_index(&versions), Some(0));
        for other in [
            source("d", "HDR10"),
            source(" h ", "SDR"),
            source("u", "unknown"),
        ] {
            assert_eq!(profile.unique_index(&[versions[0].clone(), other]), None);
        }
        assert_eq!(
            profile.unique_index(&[source(" ", "HDR10"), source("s", "SDR")]),
            None
        );
    }

    #[test]
    fn reject_incomplete_conflicting_and_multiple_video_streams() {
        let original = source("a", "SDR");
        let profile = VideoProfile::read(&original).unwrap();
        let mut other = source("b", "SDR");
        other.media_streams.as_mut().unwrap()[0].codec = Some("av1".into());
        assert_eq!(profile.unique_index(&[other]), None);
        let mut other = source("c", "SDR");
        let streams = other.media_streams.as_mut().unwrap();
        streams.push(streams[0].clone());
        assert!(VideoProfile::read(&other).is_none());
        let mut other = source("d", "SDR");
        other.media_streams.as_mut().unwrap()[0].width = None;
        assert_eq!(profile.unique_index(&[original.clone(), other]), None);
    }
}
