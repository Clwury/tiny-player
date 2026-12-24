use super::*;
use crate::emby::test_support::{auth_response, mock_server};

#[test]
fn a_late_success_cannot_confirm_a_reissued_token_with_identical_text() {
    let (submission, requests) = mock_server(vec![(200, auth_response("UHD", "same"))]);
    let server = CachedServer {
        id: "local".into(),
        endpoint: submission.endpoint,
        username: submission.username,
        password: submission.password,
        user_id: Some("user-1".into()),
        server_id: Some("remote-server".into()),
        server_name: None,
        icon_url: None,
        icon_is_custom: false,
        access_token: Some("same".into()),
        item_counts: None,
        added_at_unix: 0,
    };
    let mut client = EmbyClient::new("test".into()).unwrap();
    let changes = client.start_session(&server, true);
    let session = client.session.as_ref().unwrap();
    let original = session.token.lock().unwrap().value.clone();
    assert!(session.observe(&original, StatusCode::UNAUTHORIZED));
    let issued = session.refresh(&client, &original).unwrap().unwrap();
    assert_eq!(original, issued);
    assert!(!session.observe(&original, StatusCode::OK));
    assert!(changes.is_empty());
    assert!(!session.observe(&issued, StatusCode::UNAUTHORIZED));
    assert!(matches!(changes.try_recv(), Ok(SessionEvent::Rejected(_))));
    assert!(session.refresh(&client, &original).unwrap().is_none());
    assert!(!session.observe(&issued, StatusCode::OK));
    assert!(changes.is_empty());
    assert_eq!(requests.join().unwrap().len(), 1);
}

#[test]
fn only_a_new_401_after_the_cooldown_can_retry_a_temporary_failure() {
    let now = Instant::now();
    let later = now + REFRESH_COOLDOWN;
    let state = TokenState::CoolingDown(later);
    assert!(!state.can_refresh(now));
    assert!(state.can_refresh(later));
    for state in [
        TokenState::Rejected("denied"),
        TokenState::Refreshing,
        TokenState::AwaitingConfirmation { server_name: None },
    ] {
        assert!(!state.can_refresh(later));
    }
}

impl EmbyClient {
    pub(crate) fn expire_refresh_cooldown(&self) {
        let mut token = self.session.as_ref().unwrap().token.lock().unwrap();
        assert!(matches!(token.state, TokenState::CoolingDown(_)));
        token.state = TokenState::CoolingDown(Instant::now());
    }
}
