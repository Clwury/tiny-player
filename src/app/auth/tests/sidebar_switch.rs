use super::*;

fn pause_sidebar_switch(
    app: &Entity<TinyApp>,
    cx: &mut VisualTestContext,
) -> (CachedServer, RequestToken, gpui::EntityId) {
    let (requested, token, home_id) = app.update(cx, |app, cx| {
        let Page::Home(home) = app.shell.page() else {
            panic!("expected home");
        };
        let home_id = home.entity_id();
        let requested = app.server_feature.catalog().servers[2].clone();
        app.begin_select_server(&requested, cx);
        assert!(matches!(app.shell.page(), Page::Home(home) if home.entity_id() == home_id));
        assert_eq!(
            app.server_feature.selecting_server_id(),
            Some(requested.id.as_str())
        );
        // Complete the request explicitly below so the pending state is deterministic.
        app.server_effects.auth.cancel();
        let token = app.server_feature.authentication_token().unwrap();
        (requested, token, home_id)
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("sidebar-server-loading-login-required")
            .is_some()
    );
    assert!(cx.debug_bounds("sidebar-server-first").is_some());
    assert!(cx.debug_bounds("server-card-first").is_none());
    (requested, token, home_id)
}

#[gpui::test]
fn sidebar_loading_replaces_the_auto_start_badge_even_on_hover(cx: &mut TestAppContext) {
    const BADGE: &str = "sidebar-server-auto-start-login-required";
    const LOADING: &str = "sidebar-server-loading-login-required";
    const MORE: &str = "sidebar-server-more-login-required";

    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, cx| {
        app.server_feature.test_catalog_mut().auto_start_server_id = Some("login-required".into());
        app.sync_home_servers(cx);
    });
    cx.run_until_parked();
    let badge = cx.debug_bounds(BADGE).unwrap();
    let row = cx.debug_bounds("sidebar-server-login-required").unwrap();
    let first = cx.debug_bounds("sidebar-server-first").unwrap();

    pause_sidebar_switch(&app, cx);
    for target in [row, first] {
        cx.simulate_mouse_move(target.center(), None, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds(LOADING), Some(badge));
        assert!(cx.debug_bounds(BADGE).is_none());
        assert!(cx.debug_bounds(MORE).is_none());
    }

    cx.simulate_click(first.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds(LOADING).is_none());
    assert_eq!(cx.debug_bounds(BADGE), Some(badge));
}

#[gpui::test]
fn sidebar_login_preserves_home_until_success_and_stays_on_home_on_failure(
    cx: &mut TestAppContext,
) {
    let temp = tempfile::tempdir().unwrap();
    for success in [true, false] {
        let path = temp.path().join(format!("servers-{success}.json"));
        let (app, cx) = sidebar_window(cx);
        let (submission, requests) = crate::emby::test_support::mock_sign_in(success);
        let original_home = app.update(cx, |app, cx| {
            app.cache_save_path = Some(path.clone());
            let original = app.shell.home().unwrap().entity_id();
            let target = &mut app.server_feature.test_catalog_mut().servers[2];
            target.endpoint = submission.endpoint;
            let target = target.clone();
            app.begin_select_server(&target, cx);
            assert_eq!(app.shell.home().unwrap().entity_id(), original);
            assert_eq!(
                app.server_feature.selecting_server_id(),
                Some(target.id.as_str())
            );
            original
        });
        cx.run_until_parked();
        app.update(cx, |app, cx| app.flush_scheduled_cache_save(cx));
        let requests = requests.join().unwrap();
        assert!(requests[0].starts_with("POST /emby/Users/AuthenticateByName "));
        app.read_with(cx, |app, cx| {
            let Page::Home(home) = app.shell.page() else {
                panic!("must stay on Home");
            };
            assert!(app.server_feature.selecting_server_id().is_none());
            if success {
                assert_ne!(home.entity_id(), original_home);
                assert_eq!(home.read(cx).current_server_id(), "login-required");
                assert_eq!(
                    crate::storage::load_or_init_from(&path).unwrap().servers[2]
                        .access_token
                        .as_deref(),
                    Some("new-token")
                );
            } else {
                assert_eq!(home.entity_id(), original_home);
                assert!(app.has_app_notifications());
                assert!(
                    app.server_feature.catalog().servers[2]
                        .access_token
                        .is_none()
                );
                assert!(!path.exists());
            }
        });
        assert!(
            cx.debug_bounds("sidebar-server-loading-login-required")
                .is_none()
        );
        assert!(cx.debug_bounds("server-card-first").is_none());
    }
}

#[gpui::test]
fn reselecting_the_same_server_rejects_the_cancelled_attempt(cx: &mut TestAppContext) {
    let (app, cx) = sidebar_window(cx);
    let (requested, old, _) = pause_sidebar_switch(&app, cx);
    app.update(cx, |app, cx| {
        app.cancel_server_selection(cx);
        app.begin_select_server(&requested, cx);
        app.server_effects.auth.cancel();
        let current = app.server_feature.authentication_token().unwrap();
        assert_ne!(current, old);
        app.finish_select_server_for_test(
            requested.clone(),
            old,
            Err(anyhow::anyhow!("old failure")),
            cx,
        );
        assert_eq!(
            app.server_feature.selecting_server_id(),
            Some(requested.id.as_str())
        );
        assert!(!app.has_app_notifications());
        app.finish_select_server_for_test(
            requested,
            current,
            Err(anyhow::anyhow!("current failure")),
            cx,
        );
        assert!(app.server_feature.selecting_server_id().is_none());
        assert!(app.has_app_notifications());
    });
}

#[gpui::test]
fn cancelling_or_replacing_sidebar_switch_ignores_its_late_response(cx: &mut TestAppContext) {
    for action in ["current", "other", "back", "add", "menu"] {
        let (app, cx) = sidebar_window(cx);
        let (requested, token, original_home) = pause_sidebar_switch(&app, cx);
        let selector = match action {
            "current" => "sidebar-server-first",
            "other" => "sidebar-server-second",
            "back" => "home-back",
            "menu" => {
                let loading = cx.debug_bounds("sidebar-server-login-required").unwrap();
                cx.simulate_mouse_move(loading.center(), None, Modifiers::default());
                cx.run_until_parked();
                assert!(
                    cx.debug_bounds("sidebar-server-more-login-required")
                        .is_none()
                );
                let row = cx.debug_bounds("sidebar-server-second").unwrap();
                cx.simulate_mouse_move(row.center(), None, Modifiers::default());
                cx.run_until_parked();
                "sidebar-server-more-second"
            }
            _ => "sidebar-add-server",
        };
        let target = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(target.center(), Modifiers::default());
        cx.run_until_parked();
        app.update(cx, |app, cx| {
            assert!(app.server_feature.selecting_server_id().is_none());
            app.finish_select_server_for_test(
                requested.clone(),
                token,
                Ok(CachedServer {
                    access_token: Some("late-token".into()),
                    ..requested
                }),
                cx,
            );
            assert!(
                app.server_feature.catalog().servers[2]
                    .access_token
                    .is_none()
            );
            match app.shell.page() {
                Page::Home(home) => {
                    // Both attempted switches fail at the invalid fixture endpoint;
                    // the cancelled response must not replace the retained Home.
                    assert_eq!(home.entity_id(), original_home);
                }
                Page::Servers => assert_eq!(action, "back"),
                Page::Playback { .. } => panic!("unexpected playback"),
            }
            assert_eq!(app.add_server_dialog.is_some(), action == "add");
            assert_eq!(app.open_server_menu.is_some(), action == "menu");
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("sidebar-server-loading-login-required")
                .is_none()
        );
    }
}

#[gpui::test]
fn leaving_a_cached_switch_cancels_counts_and_ignores_the_old_feed(cx: &mut TestAppContext) {
    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, cx| {
        let target = app.server_feature.server("second").unwrap().clone();
        app.begin_select_server(&target, cx);
        let source = app.shell.home_token().unwrap();
        assert!(app.server_feature.counts_loading(&target.id));
        app.show_servers_page_from_home(cx);
        assert!(!app.server_feature.counts_loading(&target.id));
        assert!(app.server_effects.pending_entry.is_none());

        app.begin_select_server(&target, cx);
        app.dispatch_app_intent(
            AppIntent::Home {
                source,
                event: HomeEvent::InitialFeed(Ok(())),
            },
            cx,
        );
        assert!(app.server_effects.pending_entry.is_some());
    });
    cx.run_until_parked();
    app.read_with(cx, |app, _| {
        assert!(matches!(app.shell.page(), Page::Servers));
        assert!(app.has_server_page_notifications());
        assert!(!app.server_feature.counts_loading("second"));
    });
}
