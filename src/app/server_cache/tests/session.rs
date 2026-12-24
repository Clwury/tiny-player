use super::*;
use crate::emby::EmbyImageRequest;
use serde_json::json;

fn active_server(submission: &AddServerSubmission) -> CachedServer {
    CachedServer {
        endpoint: submission.endpoint.clone(),
        user_id: Some("user-1".into()),
        server_id: Some("remote-server".into()),
        ..saved_server()
    }
}

fn assert_token(request: &str, token: &str) {
    let headers = request.to_ascii_lowercase();
    assert!(headers.contains(&format!("x-emby-token: {token}\r\n")));
    assert!(headers.contains(&format!("mediabrowser token=\"{token}\"")));
}

#[test]
fn renewed_token_is_shared_by_playback_and_images_and_the_body_is_replayed_once() {
    let (submission, requests) = mock_server(vec![
        (401, json!({})),
        (200, auth_response("UHD", "new-token")),
        (200, json!({"MediaSources": []})),
        (401, json!({})),
        (200, auth_response("UHD", "next-token")),
        (401, json!({})),
        (401, json!({})),
    ]);
    let server = active_server(&submission);
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    let images = client.clone();
    client.playback_info(&server, "item", "source").unwrap();
    assert!(
        matches!(changes.try_recv(), Ok(SessionEvent::Confirmed(login)) if login.access_token == "new-token")
    );
    let image = EmbyImageRequest::primary("item", None);
    for _ in 0..2 {
        let error = images.item_image(&server, &image).unwrap_err();
        assert!(error.to_string().contains("HTTP 401"));
    }
    assert!(
        matches!(changes.try_recv(), Ok(SessionEvent::Rejected(message)) if message.contains("停止自动登录"))
    );
    assert!(changes.is_empty());
    let requests = requests.join().unwrap();
    assert!(requests[0].starts_with("POST /emby/Items/item/PlaybackInfo?"));
    assert_eq!(requests[0].lines().next(), requests[2].lines().next());
    assert_eq!(
        requests[0].split_once("\r\n\r\n").unwrap().1,
        requests[2].split_once("\r\n\r\n").unwrap().1
    );
    assert_token(&requests[0], "saved-token");
    assert_token(&requests[2], "new-token");
    for index in [1, 4] {
        assert!(requests[index].starts_with("POST /emby/Users/AuthenticateByName "));
    }
    assert_token(&requests[3], "new-token");
    for request in &requests[5..] {
        assert!(request.starts_with("GET /emby/Items/item/Images/Primary?"));
        assert_token(request, "next-token");
    }
}

#[test]
fn reissuing_the_same_token_does_not_start_another_login_on_immediate_401() {
    let (submission, requests) = mock_server(vec![
        (401, json!({})),
        (200, auth_response("UHD", "saved-token")),
        (401, json!({})),
        (401, json!({})),
    ]);
    let server = active_server(&submission);
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    for _ in 0..2 {
        assert!(client.item_counts(&server).is_err());
    }
    assert!(
        matches!(changes.try_recv(), Ok(SessionEvent::Rejected(message)) if message.contains("停止自动登录"))
    );
    assert!(changes.is_empty());
    let requests = requests.join().unwrap();
    assert!(requests[0].starts_with("GET /emby/Items/Counts "));
    assert!(requests[1].starts_with("POST /emby/Users/AuthenticateByName "));
    for request in &requests[2..] {
        assert!(request.starts_with("GET /emby/Items/Counts "));
    }
}

#[test]
fn non_401_errors_never_trigger_login_even_if_the_message_mentions_401() {
    let (submission, requests) = mock_server(vec![
        (403, json!({"Message":"HTTP 401"})),
        (500, json!({"Message":"HTTP 401"})),
        (200, json!({"MovieCount":"invalid"})),
    ]);
    let server = active_server(&submission);
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    for _ in 0..3 {
        assert!(client.item_counts(&server).is_err());
    }
    for request in requests.join().unwrap() {
        assert!(request.starts_with("GET /emby/Items/Counts "));
        assert_token(&request, "saved-token");
    }
    assert!(changes.is_empty());
}

#[test]
fn a_refresh_for_another_user_or_server_cannot_replace_the_active_token() {
    for (user, remote) in [("other", "remote-server"), ("user-1", "other")] {
        let (submission, requests) = mock_server(vec![
            (401, json!({})),
            (
                200,
                json!({"AccessToken":"wrong", "ServerId": remote, "User":{"Id":user}}),
            ),
        ]);
        let server = active_server(&submission);
        let mut client = EmbyClient::new("test".into()).unwrap();
        let changes = client.start_session(&server, true);
        assert!(client.item_counts(&server).is_err());
        assert_eq!(client.access_token(&server).unwrap(), "saved-token");
        assert!(matches!(changes.try_recv(), Ok(SessionEvent::Rejected(_))));
        assert_eq!(requests.join().unwrap().len(), 2);
    }
}

#[test]
fn transient_login_failure_waits_for_a_new_401_after_cooldown() {
    let (submission, requests) = mock_server(vec![
        (401, json!({})),
        (503, json!({})),
        (200, json!({"MovieCount": 1})),
        (401, json!({})),
        (200, json!({"MovieCount": 2})),
        (401, json!({})),
        (200, auth_response("UHD", "recovered")),
        (200, json!({"MovieCount": 3})),
    ]);
    let server = active_server(&submission);
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    assert!(client.item_counts(&server).is_err());
    assert_eq!(client.item_counts(&server).unwrap().movie_count, 1);
    assert!(client.item_counts(&server).is_err());
    assert!(changes.is_empty());
    client.expire_refresh_cooldown();
    assert_eq!(client.item_counts(&server).unwrap().movie_count, 2);
    assert!(changes.is_empty());
    assert_eq!(client.item_counts(&server).unwrap().movie_count, 3);
    assert!(
        matches!(changes.try_recv(), Ok(SessionEvent::Confirmed(login)) if login.access_token == "recovered")
    );
    let requests = requests.join().unwrap();
    for (index, request) in requests.iter().enumerate() {
        if matches!(index, 1 | 6) {
            assert!(request.starts_with("POST /emby/Users/AuthenticateByName "));
        } else {
            assert_token(
                request,
                if index == 7 {
                    "recovered"
                } else {
                    "saved-token"
                },
            );
        }
    }
}

#[test]
fn successful_api_responses_cannot_rearm_rejected_passwords() {
    for status in [401, 403] {
        let (submission, requests) = mock_server(vec![
            (401, json!({})),
            (status, json!({"Message": "invalid credentials"})),
            (200, json!({"MovieCount": 1})),
            (401, json!({})),
            (200, json!({"MovieCount": 2})),
            (401, json!({})),
        ]);
        let server = active_server(&submission);
        let mut client = EmbyClient::new("test".into()).unwrap();
        let changes = client.start_session(&server, true);
        assert!(client.item_counts(&server).is_err());
        assert!(
            matches!(changes.try_recv(), Ok(SessionEvent::Rejected(message)) if message.contains("用户名和密码"))
        );
        for count in [1, 2] {
            assert_eq!(client.item_counts(&server).unwrap().movie_count, count);
            assert!(client.item_counts(&server).is_err());
        }
        assert!(changes.is_empty());
        assert_eq!(
            requests
                .join()
                .unwrap()
                .iter()
                .filter(|req| req.starts_with("POST "))
                .count(),
            1
        );
    }
}

#[test]
fn renewed_token_waits_for_the_first_authenticated_success_and_is_confirmed_once() {
    let (submission, requests) = mock_server(vec![
        (401, json!({})),
        (200, auth_response("Renamed", "candidate")),
        (503, json!({})),
        (403, json!({})),
        (200, json!({"ServerName":"Public"})),
        (200, json!({"MovieCount": 7})),
        (200, json!({"MovieCount": 8})),
    ]);
    let server = active_server(&submission);
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    assert!(client.item_counts(&server).is_err());
    assert_eq!(client.access_token(&server).unwrap(), "candidate");
    assert!(client.item_counts(&server).is_err());
    client.public_system_info(&submission).unwrap();
    assert!(changes.is_empty(), "no authenticated success yet");
    assert_eq!(client.clone().item_counts(&server).unwrap().movie_count, 7);
    let SessionEvent::Confirmed(login) = changes.try_recv().unwrap() else {
        panic!("expected the current issuance to be confirmed");
    };
    assert_eq!(login.access_token, "candidate");
    assert_eq!(login.server_name.as_deref(), Some("Renamed"));
    assert_eq!(login.user_id, "user-1");
    assert_eq!(client.item_counts(&server).unwrap().movie_count, 8);
    assert!(changes.is_empty());
    let requests = requests.join().unwrap();
    for i in [2, 3, 5, 6] {
        assert_token(&requests[i], "candidate");
    }
}

#[test]
fn rejected_new_token_cannot_be_confirmed_or_rearmed_by_late_success() {
    let (submission, requests) = mock_server(vec![
        (401, json!({})),
        (200, auth_response("Renamed", "candidate")),
        (401, json!({})),
        (200, json!({"MovieCount": 9})),
        (401, json!({})),
        (401, json!({})),
    ]);
    let server = active_server(&submission);
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    assert!(client.item_counts(&server).is_err());
    assert!(
        matches!(changes.try_recv(), Ok(SessionEvent::Rejected(message)) if message.contains("重新进入服务器"))
    );
    assert_eq!(client.item_counts(&server).unwrap().movie_count, 9);
    for _ in 0..2 {
        assert!(client.item_counts(&server).is_err());
    }
    assert!(client.session_rejection().is_some());
    assert!(changes.is_empty());
    assert_eq!(
        requests
            .join()
            .unwrap()
            .iter()
            .filter(|req| req.starts_with("POST "))
            .count(),
        1
    );
}
