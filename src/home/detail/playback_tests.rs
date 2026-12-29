use super::{
    controller::{DetailController, DetailIntent},
    effect::{run_playback, selected_playback},
    playback::{DetailPlaybackCommand, DetailPlaybackUpdate},
};
use crate::{
    effects::WorkspaceIdentity,
    emby::{MediaSource, UserItem},
    home::detail::model::SeriesDetailModel,
    media::{
        PlaybackTrack, SavedTrackChoice,
        gateway::{PlaybackSourceGateway, ResolvedPlayback},
    },
};
use serde_json::json;
use std::sync::Mutex;

#[derive(Default)]
struct FakePlayback {
    resolve_calls: Mutex<Vec<(String, String)>>,
    track_calls: Mutex<Vec<(String, String)>>,
    fail: bool,
}
impl PlaybackSourceGateway for FakePlayback {
    fn resolve_source(&self, item: &str, source: &str) -> anyhow::Result<ResolvedPlayback> {
        self.resolve_calls
            .lock()
            .unwrap()
            .push((item.into(), source.into()));
        if self.fail {
            anyhow::bail!("offline");
        }
        Ok(resolved())
    }
    fn subtitle_tracks(&self, _: &MediaSource, playback: &ResolvedPlayback) -> Vec<PlaybackTrack> {
        self.track_calls
            .lock()
            .unwrap()
            .push((playback.item_id.clone(), playback.media_source_id.clone()));
        Vec::new()
    }
}
fn movie() -> DetailController {
    let item: UserItem =
        serde_json::from_value(json!({"Id":"list", "Name":"Movie", "Type":"Movie"})).unwrap();
    let mut model = SeriesDetailModel::new_movie(&item);
    model.item = Some(serde_json::from_value(json!({
        "Id":"list", "Name":"Movie", "Type":"Movie", "RunTimeTicks":100_000_000,
        "UserData":{"PlaybackPositionTicks":12_345_678},
        "MediaSources":[{"Id":"source", "ItemId":"physical", "Type":"Grouping"}, {"Id":"other", "ItemId":"other-physical"}]
    })).unwrap());
    model.sync_media_source_selection();
    DetailController::new(model, WorkspaceIdentity::default())
}
fn resolved() -> ResolvedPlayback {
    ResolvedPlayback {
        item_id: "resolved".into(),
        media_source_id: "resolved-source".into(),
        url: "https://example.invalid/video".into(),
        http_headers: vec![("X-Test".into(), "value".into())],
        content_length: Some(123),
        play_session_id: Some("session".into()),
    }
}
fn begin(controller: &mut DetailController) -> DetailPlaybackCommand {
    let selection = selected_playback(
        controller.view_model(),
        Default::default(),
        &Default::default(),
    );
    controller
        .begin_playback(selection, WorkspaceIdentity::default())
        .unwrap()
        .unwrap()
}

#[test]
fn padded_source_id_keeps_detail_preferences_and_completion_on_the_same_source() {
    let mut controller = movie();
    controller
        .state
        .item
        .as_mut()
        .unwrap()
        .media_sources
        .as_mut()
        .unwrap()[0]
        .id = Some(" source\t".into());
    let key = controller.view_model().track_preference_key().unwrap();
    assert_eq!(key.media_source_id, "source");
    let mut command = begin(&mut controller);
    assert!(controller.playback_selection_is_current(&command.selected));
    let gateway = FakePlayback::default();
    let response = run_playback(&gateway, &mut command);
    assert_eq!(
        *gateway.resolve_calls.lock().unwrap(),
        [(key.item_id, key.media_source_id)]
    );
    assert!(matches!(
        controller.complete_playback(command, response, &WorkspaceIdentity::default()),
        Some(DetailPlaybackUpdate::Open { .. })
    ));
}

#[test]
fn prepared_playback_keeps_grouped_ids_position_and_draft_until_success() {
    let mut controller = movie();
    controller.dispatch(DetailIntent::Subtitle(None)).unwrap();
    assert_eq!(
        controller.view_model().pending_subtitle_choice(),
        Some(&SavedTrackChoice::Off)
    );
    let gateway = FakePlayback {
        fail: true,
        ..Default::default()
    };
    let mut command = begin(&mut controller);
    assert_eq!(command.selected.item_id, "physical");
    assert_eq!(command.selected.list_item_id, "list");
    assert_eq!(command.selected.queue.current().unwrap().item_id, "list");
    assert_eq!(command.selected.playback_position_ticks, Some(12_345_678));
    assert!(
        controller
            .begin_playback(Ok(command.selected.clone()), WorkspaceIdentity::default())
            .unwrap()
            .is_none()
    );
    let response = run_playback(&gateway, &mut command);
    assert!(gateway.track_calls.lock().unwrap().is_empty());
    assert!(
        matches!(controller.complete_playback(command.clone(), response, &WorkspaceIdentity::default()), Some(DetailPlaybackUpdate::Failed(message)) if message == "获取播放地址失败：offline")
    );
    assert!(controller.view_model().pending_subtitle_choice().is_some());
    let gateway = FakePlayback::default();
    let mut retry = begin(&mut controller);
    assert!(
        controller
            .complete_playback(command, Ok(resolved()), &WorkspaceIdentity::default())
            .is_none()
    );
    let response = run_playback(&gateway, &mut retry);
    let Some(DetailPlaybackUpdate::Open { selected, playback }) =
        controller.complete_playback(retry.clone(), response, &WorkspaceIdentity::default())
    else {
        panic!("expected playback");
    };
    assert_eq!(selected.title.as_ref(), "Movie");
    assert_eq!(playback.item_id, "resolved");
    assert_eq!(playback.http_headers, [("X-Test".into(), "value".into())]);
    assert_eq!(playback.content_length, Some(123));
    assert_eq!(playback.play_session_id.as_deref(), Some("session"));
    assert!(controller.view_model().pending_subtitle_choice().is_none());
    assert_eq!(
        *gateway.resolve_calls.lock().unwrap(),
        [("physical".into(), "source".into())]
    );
    assert_eq!(
        *gateway.track_calls.lock().unwrap(),
        [("resolved".into(), "resolved-source".into())]
    );
    assert!(
        controller
            .complete_playback(
                retry,
                Err(anyhow::anyhow!("duplicate")),
                &WorkspaceIdentity::default()
            )
            .is_none()
    );
    assert!(controller.view_model().playback_failed.is_none());
}

#[test]
fn source_round_trip_navigation_and_workspace_changes_reject_old_playback_results() {
    let identity = WorkspaceIdentity::default();
    let foreign = WorkspaceIdentity {
        user_id: Some("other".into()),
        ..Default::default()
    };
    let mut controller = movie();
    let old = begin(&mut controller);
    assert!(
        controller
            .complete_playback(old.clone(), Ok(resolved()), &foreign)
            .is_none()
    );
    assert!(controller.view_model().playback_loading);
    let update = controller.dispatch(DetailIntent::MediaSource(1)).unwrap();
    assert!(update.playback_cancelled);
    controller.dispatch(DetailIntent::MediaSource(0)).unwrap();
    let current = begin(&mut controller);
    assert!(
        controller
            .complete_playback(old, Ok(resolved()), &identity)
            .is_none()
    );
    assert!(controller.view_model().playback_loading);
    let activation = controller.activation().cloned();
    controller.deactivate();
    assert!(controller.activation().is_none());
    assert!(
        controller
            .complete_playback(current.clone(), Err(anyhow::anyhow!("hidden")), &identity)
            .is_none()
    );
    controller.activate();
    assert_ne!(controller.activation(), activation.as_ref());
    let restored = begin(&mut controller);
    assert!(
        controller
            .complete_playback(current, Ok(resolved()), &identity)
            .is_none()
    );
    assert!(matches!(
        controller.complete_playback(restored, Ok(resolved()), &identity),
        Some(DetailPlaybackUpdate::Open { .. })
    ));
}

#[test]
fn missing_selection_reports_an_error_without_starting_io_or_consuming_a_draft() {
    let mut controller = movie();
    controller.state.item = None;
    let gateway = FakePlayback::default();
    let selection = selected_playback(
        controller.view_model(),
        Default::default(),
        &Default::default(),
    );
    assert!(
        matches!(controller.begin_playback(selection, WorkspaceIdentity::default()), Err(message) if message == "请选择要播放的媒体")
    );
    assert!(!controller.view_model().playback_loading);
    assert!(gateway.resolve_calls.lock().unwrap().is_empty());
    assert!(gateway.track_calls.lock().unwrap().is_empty());
}

#[test]
fn playback_info_refresh_binds_the_new_token_to_video_and_selected_external_subtitles() {
    use crate::{
        emby::{
            EmbyClient,
            test_support::{auth_response, mock_server},
        },
        player::adapter::EmbyPlaybackGateway,
    };
    let (submission, requests) = mock_server(vec![
        (401, json!({})),
        (200, auth_response("UHD", "renewed")),
        (
            200,
            json!({"MediaSources":[{
                "Id":"resolved-source", "ItemId":"resolved-item",
                "DirectStreamUrl":"/emby/Videos/resolved-item/stream"
            }]}),
        ),
    ]);
    let server = crate::server::CachedServer {
        id: "local".into(),
        endpoint: submission.endpoint,
        username: submission.username,
        password: submission.password,
        server_id: Some("remote-server".into()),
        user_id: Some("user-1".into()),
        access_token: Some("expired".into()),
        server_name: None,
        icon_url: None,
        icon_is_custom: false,
        item_counts: None,
        added_at_unix: 0,
    };
    let mut client = EmbyClient::new("test".into()).unwrap();
    let _changes = client.start_session(&server, true);
    let gateway = EmbyPlaybackGateway { client, server };
    let mut controller = movie();
    let source = &mut controller
        .state
        .item
        .as_mut()
        .unwrap()
        .media_sources
        .as_mut()
        .unwrap()[0];
    source.default_subtitle_stream_index = Some(7);
    source.media_streams = Some(
        serde_json::from_value(json!([
            {"Type":"Subtitle", "Index":7, "IsExternal":true, "Codec":"ass"},
            {"Type":"Subtitle", "Index":8, "IsExternal":true, "Codec":"srt",
             "DeliveryUrl":"/Videos/subtitles.srt?foo=1&api_key=expired"},
            {"Type":"Subtitle", "Index":9, "IsExternal":true, "Codec":"srt",
             "DeliveryUrl":"https://cdn.example.org/subtitles.srt?signature=signed"}
        ]))
        .unwrap(),
    );
    let mut command = begin(&mut controller);
    assert_eq!(
        command.selected.selected_tracks.subtitle_stream_index,
        Some(7)
    );
    assert!(
        command
            .selected
            .selected_tracks
            .subtitle_external_url
            .is_none()
    );
    let playback = run_playback(&gateway, &mut command).unwrap();
    assert!(
        playback
            .http_headers
            .contains(&("X-Emby-Token".into(), "renewed".into()))
    );
    let tracks = &command.selected.subtitle_tracks;
    assert_eq!(
        command.selected.selected_tracks.subtitle_external_url,
        tracks[0].external_url
    );
    assert!(tracks[0].external_url.as_deref().unwrap().ends_with(
        "/Videos/resolved-item/resolved-source/Subtitles/7/0/Stream.ass?api_key=renewed"
    ));
    assert!(
        tracks[1]
            .external_url
            .as_deref()
            .unwrap()
            .ends_with("/Videos/subtitles.srt?foo=1&api_key=renewed")
    );
    assert_eq!(
        tracks[2].external_url.as_deref(),
        Some("https://cdn.example.org/subtitles.srt?signature=signed")
    );
    let requests = requests.join().unwrap();
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains("x-emby-token: expired")
    );
    assert!(requests[1].starts_with("POST /emby/Users/AuthenticateByName "));
    assert!(
        requests[2]
            .to_ascii_lowercase()
            .contains("x-emby-token: renewed")
    );
}
