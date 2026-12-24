use crate::{emby::test_support::read_request, server::Protocol};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
};
use std::{io::Write, net::TcpListener, thread, time::Duration};

use gpui::{Entity, Modifiers, px, size};

use super::*;

struct MockEmby {
    submission: AddServerSubmission,
    auth_count: Arc<AtomicUsize>,
    auth_passwords: Arc<Mutex<Vec<String>>>,
    session_status: Arc<AtomicU16>,
    first_token_status: Arc<AtomicU16>,
    requests: Arc<Mutex<Vec<String>>>,
    omit_auth_metadata: Arc<AtomicBool>,
    public_status: Arc<AtomicU16>,
    views_status: Arc<AtomicU16>,
    reject_next_auth: Arc<AtomicBool>,
    reject_next_counts: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MockEmby {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let auth_count = Arc::new(AtomicUsize::new(0));
        let auth_passwords = Arc::new(Mutex::new(Vec::new()));
        let session_status = Arc::new(AtomicU16::new(200));
        let first_token_status = Arc::new(AtomicU16::new(200));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let omit_auth_metadata = Arc::new(AtomicBool::new(false));
        let public_status = Arc::new(AtomicU16::new(200));
        let views_status = Arc::new(AtomicU16::new(200));
        let reject_next_auth = Arc::new(AtomicBool::new(false));
        let reject_next_counts = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let auth_count = auth_count.clone();
            let auth_passwords = auth_passwords.clone();
            let session_status = session_status.clone();
            let first_token_status = first_token_status.clone();
            let requests = requests.clone();
            let omit_auth_metadata = omit_auth_metadata.clone();
            let public_status = public_status.clone();
            let views_status = views_status.clone();
            let reject_next_auth = reject_next_auth.clone();
            let reject_next_counts = reject_next_counts.clone();
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::Relaxed) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(stream) => stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(error) => panic!("accept failed: {error}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let request = read_request(&mut stream);
                    let target = request
                        .lines()
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .split('?')
                        .next()
                        .unwrap();
                    requests.lock().unwrap().push(target.to_owned());
                    let headers = request.to_ascii_lowercase();
                    let cached = headers.contains("x-emby-token: saved-token\r\n")
                        || headers.contains("x-emby-token: token-1\r\n");
                    let (status, body) = if request.starts_with("GET /emby/System/Info/Public ") {
                        (
                            public_status.load(Ordering::SeqCst),
                            serde_json::json!({"ServerName": "UHD", "Id": "remote-server"}),
                        )
                    } else if request.starts_with("POST /emby/Users/AuthenticateByName ") {
                        let body: serde_json::Value =
                            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1)
                                .unwrap();
                        auth_passwords
                            .lock()
                            .unwrap()
                            .push(body["Pw"].as_str().unwrap().into());
                        let count = auth_count.fetch_add(1, Ordering::SeqCst) + 1;
                        if reject_next_auth.swap(false, Ordering::SeqCst) {
                            (401, serde_json::json!({"Message": "Invalid credentials"}))
                        } else if omit_auth_metadata.load(Ordering::SeqCst) {
                            (
                                200,
                                serde_json::json!({
                                    "AccessToken":format!("token-{count}"),
                                    "SessionInfo":{"Id":"session-id","UserId":"user-1"}
                                }),
                            )
                        } else {
                            let name = if count == 1 { "UHD" } else { "Alpha TV" };
                            (200, auth_response(name, &format!("token-{count}")))
                        }
                    } else if headers.contains("x-emby-token: token-1\r\n")
                        && first_token_status.load(Ordering::SeqCst) != 200
                    {
                        (
                            first_token_status.load(Ordering::SeqCst),
                            serde_json::json!({}),
                        )
                    } else if cached
                        && target.starts_with("/emby/Users/")
                        && session_status.load(Ordering::SeqCst) != 200
                    {
                        (
                            session_status.load(Ordering::SeqCst),
                            serde_json::json!({"Message":"Unavailable"}),
                        )
                    } else if target.ends_with("/Views") || target.ends_with("/Items/Resume") {
                        assert!(headers.contains("x-emby-token: "));
                        let status = if target.ends_with("/Views") {
                            views_status.load(Ordering::SeqCst)
                        } else {
                            200
                        };
                        (status, serde_json::json!({"Items":[],"TotalRecordCount":0}))
                    } else if request.starts_with("GET /emby/Items/Counts ") {
                        if headers.contains("x-emby-token: expired-token\r\n") {
                            (401, serde_json::json!({"Message": "Expired"}))
                        } else if reject_next_counts.swap(false, Ordering::SeqCst) {
                            (503, serde_json::json!({"Message": "Unavailable"}))
                        } else {
                            (
                                200,
                                serde_json::json!({"MovieCount": 15296, "SeriesCount": 13625}),
                            )
                        }
                    } else {
                        (404, serde_json::json!({}))
                    };
                    let body = body.to_string();
                    write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            }
        });
        Self {
            submission: AddServerSubmission {
                endpoint: ServerEndpoint {
                    protocol: Protocol::Http,
                    address: "127.0.0.1".into(),
                    port,
                    path: String::new(),
                },
                username: "test-user".into(),
                password: "first-password".into(),
            },
            auth_count,
            auth_passwords,
            session_status,
            first_token_status,
            requests,
            omit_auth_metadata,
            public_status,
            views_status,
            reject_next_auth,
            reject_next_counts,
            stop,
            worker: Some(worker),
        }
    }

    fn auth_count(&self) -> usize {
        self.auth_count.load(Ordering::SeqCst)
    }
}

impl Drop for MockEmby {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn app_with_cache(
    cx: &mut TestAppContext,
    cache: ServerCache,
    path: &std::path::Path,
) -> Entity<TinyApp> {
    cx.new(|cx| {
        let mut app = TinyApp::new(cache, None, cx);
        app.cache_save_path = Some(path.to_path_buf());
        app
    })
}

#[gpui::test]
fn home_errors_other_than_401_keep_the_login_and_do_not_send_passwords(cx: &mut TestAppContext) {
    cx.update(theme::init);
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let mut cache = ServerCache::empty();
    let server = CachedServer {
        endpoint: mock.submission.endpoint.clone(),
        ..saved_server()
    };
    cache.servers.push(server.clone());
    storage::save_to(&cache, &path).unwrap();
    let app = app_with_cache(cx, cache, &path);
    for status in [403, 404, 429, 503] {
        mock.session_status.store(status, Ordering::SeqCst);
        app.update(cx, |app, cx| app.begin_select_server(&server, cx));
        cx.run_until_parked();
        assert_eq!(mock.auth_count(), 0);
        app.read_with(cx, |app, _| {
            assert!(matches!(app.shell.page(), Page::Servers));
            assert!(app.has_server_page_notifications());
            assert_eq!(app.server_feature.server(&server.id), Some(&server));
        });
    }
    assert_eq!(storage::load_or_init_from(&path).unwrap().servers, [server]);
}

fn expired_server(mock: &MockEmby) -> CachedServer {
    CachedServer {
        endpoint: mock.submission.endpoint.clone(),
        user_id: Some("user-1".into()),
        server_id: Some("remote-server".into()),
        access_token: Some("expired-token".into()),
        ..saved_server()
    }
}

#[gpui::test]
fn expiration_after_entry_retries_counts_and_persists_the_new_token(cx: &mut TestAppContext) {
    cx.update(theme::init);
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let mut cache = ServerCache::empty();
    let server = expired_server(&mock);
    cache.servers.push(server.clone());
    let app = app_with_cache(cx, cache, &path);
    app.update(cx, |app, cx| app.begin_select_server(&server, cx));
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 1);
    app.update(cx, |app, cx| {
        assert!(matches!(app.shell.page(), Page::Home(_)));
        assert!(!app.server_feature.counts_loading(&server.id));
        app.flush_scheduled_cache_save(cx);
    });
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(saved.servers[0].access_token.as_deref(), Some("token-1"));
    assert_eq!(
        saved.servers[0].item_counts.as_ref().unwrap().movie_count,
        15296
    );
}

#[test]
fn concurrent_requests_share_one_login_even_if_the_password_or_new_token_is_rejected() {
    for (reject_password, reject_token) in [(false, false), (true, false), (false, true)] {
        let mock = MockEmby::new();
        mock.reject_next_auth
            .store(reject_password, Ordering::SeqCst);
        if reject_token {
            mock.first_token_status.store(401, Ordering::SeqCst);
        }
        let reject = reject_password || reject_token;
        let server = expired_server(&mock);
        let mut client = EmbyClient::new("test".into()).unwrap();
        let changes = client.start_session(&server, true);
        let start = std::sync::Barrier::new(6);
        thread::scope(|scope| {
            for _ in 0..6 {
                let client = client.clone();
                let (start, server) = (&start, &server);
                scope.spawn(move || {
                    start.wait();
                    assert_eq!(client.item_counts(server).is_err(), reject);
                });
            }
        });
        assert_eq!(mock.auth_count(), 1);
        if reject {
            assert!(matches!(changes.try_recv(), Ok(SessionEvent::Rejected(_))));
        } else {
            assert!(
                matches!(changes.try_recv(), Ok(SessionEvent::Confirmed(login)) if login.access_token == "token-1")
            );
            let headers = client.playback_http_headers(&server).unwrap();
            assert!(headers.contains(&("X-Emby-Token".into(), "token-1".into())));
        }
        assert!(changes.is_empty());
    }
}

#[gpui::test]
fn auto_start_cards_and_sidebar_switches_reuse_valid_cached_tokens(cx: &mut TestAppContext) {
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let mut cache = ServerCache::empty();
    cache.servers = ["first", "second"]
        .into_iter()
        .map(|id| CachedServer {
            id: id.into(),
            endpoint: mock.submission.endpoint.clone(),
            username: format!("{id}-user"),
            password: mock.submission.password.clone(),
            icon_url: None,
            ..saved_server()
        })
        .collect();
    cache.auto_start_server_id = Some("first".into());
    storage::save_to(&cache, &path).unwrap();
    cx.update(theme::init);
    let (app, cx) = cx.add_window_view(|_, cx| {
        let mut app = TinyApp::new(cache, None, cx);
        app.cache_save_path = Some(path.clone());
        app.window_persistence_enabled = false;
        app
    });
    cx.simulate_resize(size(px(1100.0), px(720.0)));
    cx.run_until_parked();
    assert_eq!(
        mock.auth_count(),
        0,
        "auto-start must reuse the saved token"
    );
    assert_eq!(
        storage::load_or_init_from(&path).unwrap().servers[0]
            .access_token
            .as_deref(),
        Some("saved-token")
    );

    app.update(cx, |app, cx| app.show_servers_page_from_home(cx));
    cx.run_until_parked();
    for (selector, id) in [
        ("server-card-first", "first"),
        ("sidebar-server-second", "second"),
        ("sidebar-server-first", "first"),
    ] {
        let target = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(target.center(), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(mock.auth_count(), 0);
        app.read_with(cx, |app, cx| {
            let Page::Home(home) = app.shell.page() else {
                panic!("authentication must open the requested server");
            };
            assert_eq!(home.read(cx).current_server_id(), id);
            assert_eq!(
                app.server_feature
                    .server(id)
                    .unwrap()
                    .access_token
                    .as_deref(),
                Some("saved-token")
            );
        });
        let saved = storage::load_or_init_from(&path).unwrap();
        assert_eq!(saved.servers.len(), 2);
        assert_eq!(
            saved
                .servers
                .iter()
                .find(|server| server.id == id)
                .unwrap()
                .access_token
                .as_deref(),
            Some("saved-token")
        );
    }
    let requests = mock.requests.lock().unwrap();
    assert!(requests.iter().all(|path| matches!(
        path.as_str(),
        "/emby/Users/user/Views" | "/emby/Users/user/Items/Resume" | "/emby/Items/Counts"
    )));
    assert!(requests.iter().any(|path| path.ends_with("/Views")));
    assert!(requests.iter().any(|path| path.ends_with("/Items/Resume")));
}

#[gpui::test]
fn newly_added_sidebar_server_authenticates_without_returning_to_cards(cx: &mut TestAppContext) {
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let client = EmbyClient::new("test-device".into()).unwrap();
    let mut added = prepare_server(&client, &mock.submission, None).unwrap();
    added.id = "newly-added".into();
    added.icon_url = None;
    let current = CachedServer {
        id: "current".into(),
        icon_url: None,
        ..saved_server()
    };
    cx.update(theme::init);
    let (app, cx) = cx.add_window_view(|_, cx| {
        let mut cache = ServerCache::empty();
        cache.servers.push(current.clone());
        let mut app = TinyApp::new(cache, None, cx);
        app.cache_save_path = Some(path.clone());
        app.window_persistence_enabled = false;
        app.open_home_for_server_for_test(current.clone(), cx);
        let dialog = cx.new(AddServerDialogState::new);
        app.add_server_dialog = Some(dialog.clone());
        app.finish_save_server(dialog, Ok(added.clone()), cx);
        app
    });
    cx.simulate_resize(size(px(1100.0), px(720.0)));
    cx.run_until_parked();
    let original_home = app.read_with(cx, |app, _| match app.shell.page() {
        Page::Home(home) => home.entity_id(),
        _ => panic!("adding a server must retain Home"),
    });
    assert_eq!(mock.auth_count(), 0);
    let saw_cards = std::rc::Rc::new(std::cell::Cell::new(false));
    let _subscription = cx.update(|_, cx| {
        cx.observe(&app, {
            let saw_cards = saw_cards.clone();
            move |app, cx| {
                if matches!(app.read(cx).shell.page(), Page::Servers) {
                    saw_cards.set(true);
                }
            }
        })
    });
    let item = cx.debug_bounds("sidebar-server-newly-added").unwrap();
    cx.simulate_click(item.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 1);
    assert!(
        !saw_cards.get(),
        "sidebar login must never switch through the cards page"
    );
    assert!(cx.debug_bounds("server-card-current").is_none());
    app.read_with(cx, |app, cx| {
        let Page::Home(home) = app.shell.page() else {
            panic!("expected target Home");
        };
        assert_ne!(home.entity_id(), original_home);
        assert_eq!(home.read(cx).current_server_id(), added.id);
        assert!(app.server_feature.selecting_server_id().is_none());
    });
    app.update(cx, |app, cx| app.flush_scheduled_cache_save(cx));
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(saved.servers[1].access_token.as_deref(), Some("token-1"));
}

#[gpui::test]
fn restart_reuses_the_token_but_a_password_edit_requires_login_on_next_entry(
    cx: &mut TestAppContext,
) {
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let client = EmbyClient::new("test-device".into()).unwrap();
    cx.update(theme::init);
    let app = app_with_cache(cx, ServerCache::empty(), &path);
    let pending = prepare_server(&client, &mock.submission, None).unwrap();
    app.update(cx, |app, cx| {
        let dialog = cx.new(AddServerDialogState::new);
        app.add_server_dialog = Some(dialog.clone());
        app.finish_save_server(dialog, Ok(pending.clone()), cx);
        assert!(app.add_server_dialog.is_none());
        assert!(matches!(app.shell.page(), Page::Servers));
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 0);
    app.update(cx, |app, cx| app.flush_scheduled_cache_save(cx));
    let saved = storage::load_or_init_from(&path).unwrap();
    assert!(
        saved.servers[0]
            .icon_url
            .as_deref()
            .unwrap()
            .ends_with("/UHD-emby.png")
    );
    assert!(
        storage::load_or_init_from(&path).unwrap().servers[0]
            .access_token
            .is_none()
    );

    app.update(cx, |app, cx| {
        app.begin_select_server(&pending, cx);
        app.begin_select_server(&pending, cx);
        assert_eq!(
            app.server_feature.selecting_server_id(),
            Some(pending.id.as_str())
        );
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 1);
    app.read_with(cx, |app, _| {
        assert!(matches!(app.shell.page(), Page::Home(_)));
        assert!(app.server_feature.selecting_server_id().is_none());
        assert_eq!(
            app.server_feature.catalog().servers[0]
                .access_token
                .as_deref(),
            Some("token-1")
        );
        assert!(
            app.server_feature.catalog().servers[0]
                .icon_url
                .as_deref()
                .unwrap()
                .ends_with("/UHD-emby.png")
        );
        assert_eq!(
            app.server_feature.test_state().counts[&pending.id].movie_count,
            15296
        );
    });

    app.update(cx, |app, cx| {
        app.show_servers_page_from_home(cx);
        // An old card snapshot must still use the latest saved session.
        app.begin_select_server(&pending, cx);
        app.flush_scheduled_cache_save(cx);
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 1);
    drop(app);
    cx.run_until_parked();

    let cache = storage::load_or_init_from(&path).unwrap();
    let previously_authenticated = cache.servers[0].clone();
    let app = app_with_cache(cx, cache, &path);
    app.update(cx, |app, cx| {
        app.begin_select_server(&previously_authenticated, cx)
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 1, "restart must reuse the saved token");
    let previously_authenticated =
        app.read_with(cx, |app, _| app.server_feature.catalog().servers[0].clone());

    app.update(cx, |app, cx| {
        let home = app.shell.home().unwrap().entity_id();
        let dialog =
            cx.new(|cx| AddServerDialogState::from_props((&previously_authenticated).into(), cx));
        app.add_server_dialog = Some(dialog.clone());
        app.finish_save_server(dialog, Ok(previously_authenticated.clone()), cx);
        assert_eq!(app.shell.home().unwrap().entity_id(), home);
        assert!(
            app.emby_client
                .as_ref()
                .unwrap()
                .has_session_for(&previously_authenticated)
        );
        assert_eq!(
            app.server_feature.server(&pending.id),
            Some(&previously_authenticated)
        );
    });

    let edited_submission = AddServerSubmission {
        password: "edited-password".into(),
        ..mock.submission.clone()
    };
    let edited =
        prepare_server(&client, &edited_submission, Some(&previously_authenticated)).unwrap();
    app.update(cx, |app, cx| {
        let dialog =
            cx.new(|cx| AddServerDialogState::from_props((&previously_authenticated).into(), cx));
        app.add_server_dialog = Some(dialog.clone());
        app.finish_save_server(dialog, Ok(edited), cx);
        assert!(matches!(app.shell.page(), Page::Servers));
        assert!(
            !app.emby_client
                .as_ref()
                .unwrap()
                .has_session_for(&previously_authenticated)
        );
        let saved = app.server_feature.server(&pending.id).unwrap();
        assert!(saved.access_token.is_none() && saved.user_id.is_none());
        assert_eq!(saved.server_id, previously_authenticated.server_id);
        assert_eq!(saved.server_name, previously_authenticated.server_name);
        assert_eq!(saved.icon_url, previously_authenticated.icon_url);
        assert_eq!(
            app.server_feature.test_state().counts[&pending.id].movie_count,
            15296
        );
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 1, "saving an edit must not authenticate");
    let cache = storage::load_or_init_from(&path).unwrap();
    assert!(cache.servers[0].access_token.is_none() && cache.servers[0].user_id.is_none());
    assert_eq!(cache.servers[0].password, "edited-password");
    assert_eq!(
        cache.servers[0].item_counts,
        previously_authenticated.item_counts
    );
    drop(app);
    cx.run_until_parked();
    let app = app_with_cache(cx, cache, &path);

    // The mock still accepts token-1. Even a stale card must sign in first.
    mock.requests.lock().unwrap().clear();
    app.update(cx, |app, cx| {
        app.begin_select_server(&previously_authenticated, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        mock.requests.lock().unwrap()[0],
        "/emby/Users/AuthenticateByName"
    );
    assert_eq!(mock.auth_count(), 2);
    app.update(cx, |app, cx| app.flush_scheduled_cache_save(cx));
    assert_eq!(
        storage::load_or_init_from(&path).unwrap().servers[0]
            .access_token
            .as_deref(),
        Some("token-2")
    );
    app.read_with(cx, |app, _| {
        assert!(matches!(app.shell.page(), Page::Home(_)));
        assert_eq!(app.server_feature.catalog().servers[0].id, pending.id);
        assert_eq!(
            app.server_feature.catalog().servers[0]
                .access_token
                .as_deref(),
            Some("token-2")
        );
        assert!(
            app.server_feature.catalog().servers[0]
                .icon_url
                .as_deref()
                .unwrap()
                .ends_with("/AlphaTV-emby.png")
        );
    });
    app.update(cx, |app, cx| {
        app.show_servers_page_from_home(cx);
        app.begin_select_server(&previously_authenticated, cx);
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 2);
    assert_eq!(
        *mock.auth_passwords.lock().unwrap(),
        ["first-password", "edited-password"]
    );
}

#[gpui::test]
fn readding_with_a_wrong_password_never_falls_back_to_the_previous_session(
    cx: &mut TestAppContext,
) {
    cx.update(theme::init);
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let server = CachedServer {
        username: mock.submission.username.clone(),
        password: mock.submission.password.clone(),
        access_token: Some("saved-token".into()),
        ..expired_server(&mock)
    };
    let mut cache = ServerCache::empty();
    cache.servers.push(server.clone());
    let app = app_with_cache(cx, cache, &path);
    app.update(cx, |app, cx| app.begin_select_server(&server, cx));
    cx.run_until_parked();
    let client = app.read_with(cx, |app, _| app.emby_client.clone().unwrap());
    let unchanged = prepare_server(&client, &mock.submission, None).unwrap();
    let changed = prepare_server(
        &client,
        &AddServerSubmission {
            password: "wrong".into(),
            ..mock.submission.clone()
        },
        None,
    )
    .unwrap();
    app.update(cx, |app, cx| {
        let home = app.shell.home().unwrap().entity_id();
        let dialog = cx.new(AddServerDialogState::new);
        app.add_server_dialog = Some(dialog.clone());
        app.finish_save_server(dialog, Ok(unchanged), cx);
        assert_eq!(app.shell.home().unwrap().entity_id(), home);
        let saved = app.server_feature.server(&server.id).unwrap().clone();
        assert_eq!(saved.access_token, server.access_token);

        let dialog = cx.new(AddServerDialogState::new);
        app.add_server_dialog = Some(dialog.clone());
        app.cache_save_path = Some(path.join("invalid.json"));
        app.finish_save_server(dialog.clone(), Ok(changed.clone()), cx);
        assert_eq!(app.shell.home().unwrap().entity_id(), home);
        assert!(app.emby_client.as_ref().unwrap().has_session_for(&server));
        assert_eq!(app.server_feature.server(&server.id), Some(&saved));

        app.cache_save_path = Some(path.clone());
        app.finish_save_server(dialog, Ok(changed), cx);
        assert!(matches!(app.shell.page(), Page::Servers));
        assert!(!app.emby_client.as_ref().unwrap().has_session_for(&server));
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 0);
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(saved.servers.len(), 1);
    let edited = &saved.servers[0];
    assert_eq!(edited.id, server.id);
    assert!(edited.access_token.is_none() && edited.user_id.is_none());

    mock.requests.lock().unwrap().clear();
    mock.reject_next_auth.store(true, Ordering::SeqCst);
    app.update(cx, |app, cx| app.begin_select_server(&server, cx));
    cx.run_until_parked();
    assert_eq!(*mock.auth_passwords.lock().unwrap(), ["wrong"]);
    assert_eq!(
        *mock.requests.lock().unwrap(),
        ["/emby/Users/AuthenticateByName"]
    );
    app.update(cx, |app, cx| {
        assert!(matches!(app.shell.page(), Page::Servers));
        assert!(app.has_server_page_notifications());
        assert_eq!(app.server_feature.server(&server.id), Some(edited));
        app.flush_scheduled_cache_save(cx);
    });
    assert_eq!(
        storage::load_or_init_from(&path).unwrap().servers,
        saved.servers
    );
}

#[gpui::test]
fn failed_entry_preserves_pending_and_existing_caches_and_can_be_retried(cx: &mut TestAppContext) {
    cx.update(theme::init);
    for cached in [false, true] {
        let mock = MockEmby::new();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let server = if cached {
            CachedServer {
                endpoint: mock.submission.endpoint.clone(),
                password: "saved-password".into(),
                server_id: Some("remote-server".into()),
                user_id: Some("user-1".into()),
                item_counts: Some(CachedItemCounts {
                    movie_count: 10,
                    series_count: 20,
                }),
                ..saved_server()
            }
        } else {
            pending_server(&mock.submission)
        };
        let mut cache = ServerCache::empty();
        cache.servers.push(server.clone());
        storage::save_to(&cache, &path).unwrap();
        let app = app_with_cache(cx, cache, &path);
        mock.session_status.store(401, Ordering::SeqCst);
        mock.reject_next_auth.store(true, Ordering::SeqCst);
        app.update(cx, |app, cx| app.begin_select_server(&server, cx));
        cx.run_until_parked();
        assert_eq!(mock.auth_count(), 1);
        let before = serde_json::to_value(&server).unwrap();
        app.read_with(cx, |app, _| {
            assert!(matches!(app.shell.page(), Page::Servers));
            assert!(app.server_feature.selecting_server_id().is_none());
            assert!(app.has_server_page_notifications());
            assert_eq!(app.app_notifications.iter().count(), 1);
            assert!(
                app.app_notifications
                    .iter()
                    .next()
                    .unwrap()
                    .notification
                    .message
                    .contains("用户名和密码")
            );
            assert_eq!(
                serde_json::to_value(&app.server_feature.catalog().servers[0]).unwrap(),
                before
            );
            if cached {
                assert_eq!(
                    app.server_feature.test_state().counts[&server.id].movie_count,
                    10
                );
                assert_eq!(
                    app.server_feature.test_state().counts[&server.id].series_count,
                    20
                );
            }
        });
        assert_eq!(
            serde_json::to_value(&storage::load_or_init_from(&path).unwrap().servers[0]).unwrap(),
            before
        );
        app.update(cx, |app, cx| app.begin_select_server(&server, cx));
        cx.run_until_parked();
        assert_eq!(mock.auth_count(), 2);
        app.read_with(cx, |app, _| {
            assert!(matches!(app.shell.page(), Page::Home(_)));
            assert_eq!(
                app.server_feature.catalog().servers[0]
                    .access_token
                    .as_deref(),
                Some("token-2")
            );
            assert_eq!(
                app.server_feature.test_state().counts[&server.id].movie_count,
                15296
            );
        });
        drop(app);
        cx.run_until_parked();
    }
}

#[gpui::test]
fn count_refresh_failure_after_edit_preserves_cached_totals_until_success(cx: &mut TestAppContext) {
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    cx.update(theme::init);
    let server = CachedServer {
        endpoint: mock.submission.endpoint.clone(),
        item_counts: Some(CachedItemCounts {
            movie_count: 10,
            series_count: 20,
        }),
        ..saved_server()
    };
    let mut cache = ServerCache::empty();
    cache.servers.push(server.clone());
    storage::save_to(&cache, &path).unwrap();
    let app = app_with_cache(cx, cache, &path);
    mock.reject_next_counts.store(true, Ordering::SeqCst);
    app.update(cx, |app, cx| {
        app.begin_select_server(&server, cx);
        assert_eq!(
            app.server_feature.test_state().counts[&server.id].movie_count,
            10
        );
    });
    cx.run_until_parked();
    assert_eq!(mock.auth_count(), 0);
    app.read_with(cx, |app, _| {
        assert!(matches!(app.shell.page(), Page::Home(_)));
        assert_eq!(
            app.server_feature.catalog().servers[0]
                .access_token
                .as_deref(),
            Some("saved-token")
        );
        assert!(
            app.server_feature
                .test_state()
                .counts_failed
                .contains(&server.id)
        );
        assert_eq!(
            app.server_feature.test_state().counts[&server.id].movie_count,
            10
        );
        assert_eq!(
            app.server_feature.test_state().counts[&server.id].series_count,
            20
        );
        assert_eq!(
            app.server_feature.catalog().servers[0].item_counts,
            server.item_counts
        );
    });
    assert_eq!(
        storage::load_or_init_from(&path).unwrap().servers[0].item_counts,
        server.item_counts
    );
    app.update(cx, |app, cx| {
        app.refresh_saved_server_counts(&server.id, cx);
        assert_eq!(
            app.server_feature.test_state().counts[&server.id].movie_count,
            10
        );
    });
    cx.run_until_parked();
    app.update(cx, |app, cx| {
        assert!(
            !app.server_feature
                .test_state()
                .counts_failed
                .contains(&server.id)
        );
        assert_eq!(
            app.server_feature.test_state().counts[&server.id].movie_count,
            15296
        );
        assert_eq!(
            app.server_feature.test_state().counts[&server.id].series_count,
            13625
        );
        app.flush_scheduled_cache_save(cx);
    });
    assert_eq!(
        storage::load_or_init_from(&path).unwrap().servers[0]
            .item_counts
            .as_ref()
            .unwrap()
            .movie_count,
        15296
    );
}

#[gpui::test]
fn a_single_failed_home_section_does_not_revert_the_selection(cx: &mut TestAppContext) {
    cx.update(theme::init);
    let mock = MockEmby::new();
    mock.views_status.store(503, Ordering::SeqCst);
    mock.reject_next_counts.store(true, Ordering::SeqCst);
    let temp = tempfile::tempdir().unwrap();
    let server = CachedServer {
        endpoint: mock.submission.endpoint.clone(),
        ..saved_server()
    };
    let mut cache = ServerCache::empty();
    cache.servers.push(server.clone());
    let app = app_with_cache(cx, cache, &temp.path().join("servers.json"));
    app.update(cx, |app, cx| app.begin_select_server(&server, cx));
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(matches!(app.shell.page(), Page::Home(_)));
        assert!(app.server_effects.pending_entry.is_none());
    });
    assert_eq!(mock.auth_count(), 0);
}

#[gpui::test]
fn missing_login_name_updates_in_the_background_and_keeps_the_cached_name_on_failure(
    cx: &mut TestAppContext,
) {
    cx.update(theme::init);
    for status in [200, 503] {
        let mock = MockEmby::new();
        mock.omit_auth_metadata.store(true, Ordering::SeqCst);
        mock.public_status.store(status, Ordering::SeqCst);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        let server = CachedServer {
            server_name: Some("Cached".into()),
            server_id: None,
            ..pending_server(&mock.submission)
        };
        cache.servers.push(server.clone());
        let app = app_with_cache(cx, cache, &path);
        app.update(cx, |app, cx| app.begin_select_server(&server, cx));
        cx.run_until_parked();
        app.update(cx, |app, cx| {
            assert!(matches!(app.shell.page(), Page::Home(_)));
            app.flush_scheduled_cache_save(cx);
        });
        let cache = storage::load_or_init_from(&path).unwrap();
        let server = &cache.servers[0];
        assert_eq!(server.access_token.as_deref(), Some("token-1"));
        assert_eq!(server.item_counts.as_ref().unwrap().movie_count, 15296);
        if status == 200 {
            assert_eq!(server.server_id.as_deref(), Some("remote-server"));
            assert_eq!(server.server_name.as_deref(), Some("UHD"));
            // Requests from the mounted page retain their pre-metadata identity.
            let mut mounted = server.clone();
            mounted.server_id = None;
            let client = app.read_with(cx, |app, _| app.emby_client.clone().unwrap());
            assert!(client.has_session_for(server));
            mock.omit_auth_metadata.store(false, Ordering::SeqCst);
            mock.session_status.store(401, Ordering::SeqCst);
            client.user_views(&mounted).unwrap();
            cx.run_until_parked();
            app.read_with(cx, |app, _| {
                let latest = app.server_feature.server(&server.id).unwrap();
                assert_eq!(latest.access_token.as_deref(), Some("token-2"));
                assert_eq!(latest.server_name.as_deref(), Some("Alpha TV"));
            });
            assert!(
                server
                    .icon_url
                    .as_deref()
                    .unwrap()
                    .ends_with("/UHD-emby.png")
            );
        } else {
            assert_eq!(server.server_name.as_deref(), Some("Cached"));
        }
        assert_eq!(
            mock.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.as_str() == "/emby/System/Info/Public")
                .count(),
            1
        );
    }
}

#[gpui::test]
fn failed_cached_switch_discards_candidate_counts_and_resumes_the_original_session(
    cx: &mut TestAppContext,
) {
    cx.update(theme::init);
    let original = MockEmby::new();
    let unavailable = MockEmby::new();
    let client = EmbyClient::new("test".into()).unwrap();
    let server = login_with_password(&client, &pending_server(&original.submission));
    let candidate = CachedServer {
        id: "candidate".into(),
        endpoint: unavailable.submission.endpoint.clone(),
        item_counts: Some(CachedItemCounts {
            movie_count: 12,
            series_count: 34,
        }),
        ..saved_server()
    };
    let mut cache = ServerCache::empty();
    cache.servers = vec![server.clone(), candidate.clone()];
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let app = app_with_cache(cx, cache, &path);
    app.update(cx, |app, cx| app.begin_select_server(&server, cx));
    cx.run_until_parked();
    unavailable.session_status.store(503, Ordering::SeqCst);
    let home_id = app.update(cx, |app, cx| {
        let original_id = app.shell.home().unwrap().entity_id();
        app.begin_select_server(&candidate, cx);
        assert_ne!(app.shell.home().unwrap().entity_id(), original_id);
        original_id
    });
    cx.run_until_parked();
    let restored = app.read_with(cx, |app, _| {
        assert_eq!(app.shell.home().unwrap().entity_id(), home_id);
        assert_eq!(app.server_feature.server(&candidate.id), Some(&candidate));
        assert!(!app.server_feature.counts_loading(&candidate.id));
        assert!(app.has_app_notifications());
        app.emby_client.clone().unwrap()
    });
    assert_eq!(unavailable.auth_count(), 0);
    original.session_status.store(401, Ordering::SeqCst);
    restored.user_views(&server).unwrap();
    cx.run_until_parked();
    assert_eq!(original.auth_count(), 2);
    app.update(cx, |app, cx| app.flush_scheduled_cache_save(cx));
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(saved.servers[0].access_token.as_deref(), Some("token-2"));
    assert_eq!(saved.servers[1], candidate);
}

#[gpui::test]
fn a_rejected_new_token_is_never_saved_and_reopening_allows_a_manual_retry(
    cx: &mut TestAppContext,
) {
    cx.update(theme::init);
    for reused in [false, true] {
        let mock = MockEmby::new();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let server = if reused {
            CachedServer {
                access_token: Some("saved-token".into()),
                ..expired_server(&mock)
            }
        } else {
            pending_server(&mock.submission)
        };
        let mut cache = ServerCache::empty();
        cache.servers.push(server.clone());
        storage::save_to(&cache, &path).unwrap();
        let app = app_with_cache(cx, cache, &path);
        mock.session_status.store(401, Ordering::SeqCst);
        mock.first_token_status.store(401, Ordering::SeqCst);
        app.update(cx, |app, cx| app.begin_select_server(&server, cx));
        cx.run_until_parked();
        assert_eq!(mock.auth_count(), 1);
        app.update(cx, |app, cx| {
            assert!(matches!(app.shell.page(), Page::Servers));
            assert_eq!(app.app_notifications.iter().count(), 1);
            let notification = &app.app_notifications.iter().next().unwrap().notification;
            assert!(notification.message.contains("停止自动登录"));
            assert_eq!(app.server_feature.server(&server.id), Some(&server));
            app.flush_scheduled_cache_save(cx);
            app.save_cache().unwrap();
        });
        assert_eq!(
            storage::load_or_init_from(&path).unwrap().servers,
            std::slice::from_ref(&server)
        );
        app.update(cx, |app, cx| app.begin_select_server(&server, cx));
        cx.run_until_parked();
        assert_eq!(mock.auth_count(), 2);
        app.update(cx, |app, cx| {
            assert!(matches!(app.shell.page(), Page::Home(_)));
            assert!(!app.has_app_notifications());
            app.flush_scheduled_cache_save(cx);
        });
        let stored = storage::load_or_init_from(&path).unwrap();
        assert_eq!(stored.servers[0].access_token.as_deref(), Some("token-2"));
        assert_eq!(stored.servers[0].server_name.as_deref(), Some("Alpha TV"));
    }
}

#[gpui::test]
fn unrelated_saves_keep_the_old_login_until_an_authenticated_request_succeeds(
    cx: &mut TestAppContext,
) {
    cx.update(theme::init);
    let mock = MockEmby::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let server = CachedServer {
        server_name: Some("Original".into()),
        access_token: Some("saved-token".into()),
        ..expired_server(&mock)
    };
    let mut cache = ServerCache::empty();
    cache.servers.push(server.clone());
    let app = app_with_cache(cx, cache, &path);
    app.update(cx, |app, cx| app.begin_select_server(&server, cx));
    cx.run_until_parked();
    let client = app.read_with(cx, |app, _| app.emby_client.clone().unwrap());
    mock.session_status.store(401, Ordering::SeqCst);
    mock.first_token_status.store(503, Ordering::SeqCst);
    assert!(client.user_views(&server).is_err());
    assert_eq!(client.access_token(&server).unwrap(), "token-1");
    cx.run_until_parked();
    app.update(cx, |app, cx| {
        app.flush_scheduled_cache_save(cx);
        app.save_cache().unwrap();
    });
    let old = storage::load_or_init_from(&path).unwrap();
    assert_eq!(old.servers[0].access_token, server.access_token);
    assert_eq!(old.servers[0].server_name, server.server_name);
    mock.first_token_status.store(200, Ordering::SeqCst);
    client.item_counts(&server).unwrap();
    cx.run_until_parked();
    app.update(cx, |app, cx| app.flush_scheduled_cache_save(cx));
    let new = storage::load_or_init_from(&path).unwrap();
    assert_eq!(new.servers[0].access_token.as_deref(), Some("token-1"));
    assert_eq!(new.servers[0].server_name.as_deref(), Some("UHD"));
    assert_eq!(mock.auth_count(), 1);
}
