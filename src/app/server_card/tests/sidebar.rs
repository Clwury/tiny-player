use super::*;

fn sidebar_window(cx: &mut TestAppContext) -> (Entity<TinyApp>, &mut VisualTestContext) {
    let cache = server_cache_with_ids(&["first", "second", "third"]);
    let (app, cx) = servers_window_with_cache(cx, cache);
    app.update(cx, |app, cx| {
        app.server_feature.test_catalog_mut().auto_start_server_id = Some("first".into());
        app.open_home_for_server_for_test(app.server_feature.catalog().servers[0].clone(), cx);
    });
    cx.simulate_resize(size(px(1100.0), px(600.0)));
    cx.run_until_parked();
    (app, cx)
}

fn home_id(app: &Entity<TinyApp>, cx: &VisualTestContext) -> EntityId {
    app.read_with(cx, |app, _| match app.shell.page() {
        Page::Home(home) => home.entity_id(),
        _ => panic!("sidebar actions must preserve the Home page"),
    })
}

fn assert_saved_order(app: &Entity<TinyApp>, cx: &VisualTestContext, expected: &[&str]) {
    app.read_with(cx, |app, _| {
        let snapshot = app.cache_snapshot();
        for servers in [&app.server_feature.catalog().servers, &snapshot.servers] {
            assert_eq!(
                servers
                    .iter()
                    .map(|server| server.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        assert!(app.server_feature.selecting_server_id().is_none());
    });
}

fn click_item(cx: &mut VisualTestContext, selector: &'static str) {
    let item = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_mouse_move(item.center(), None, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_click(item.center(), Modifiers::default());
    cx.run_until_parked();
}

fn open_sidebar_menu(cx: &mut VisualTestContext, row: &'static str, button: &'static str) {
    let bounds = cx.debug_bounds(row).unwrap();
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
    cx.run_until_parked();
    let more = cx
        .debug_bounds(button)
        .unwrap_or_else(|| panic!("hover on {row} should show {button}"));
    assert!(more.center().x > bounds.center().x && bounds.contains(&more.center()));
    click_item(cx, button);
    let menu = cx.debug_bounds("server-context-menu").unwrap();
    assert_eq!(menu.right(), more.right());
    assert_eq!(menu.top(), more.bottom() + px(4.0));
}

#[gpui::test]
fn sidebar_more_is_row_scoped_and_opens_the_card_menu_without_switching(cx: &mut TestAppContext) {
    let (app, cx) = sidebar_window(cx);
    let home = home_id(&app, cx);
    let badge = cx.debug_bounds("sidebar-server-auto-start-first").unwrap();
    assert!(cx.debug_bounds("sidebar-server-more-first").is_none());
    assert!(cx.debug_bounds("sidebar-server-more-second").is_none());
    open_sidebar_menu(cx, "sidebar-server-second", "sidebar-server-more-second");
    assert!(cx.debug_bounds("sidebar-server-more-first").is_none());
    for selector in [
        "server-context-menu-编辑",
        "server-context-menu-选择图标",
        "server-context-menu-自动启动",
        "server-context-menu-删除",
    ] {
        assert!(cx.debug_bounds(selector).is_some());
    }
    app.read_with(cx, |app, _| {
        assert_eq!(app.server_feature.menu().unwrap().server_id, "second");
        assert!(app.server_feature.selecting_server_id().is_none());
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-context-menu").is_none());
    let first = cx.debug_bounds("sidebar-server-first").unwrap();
    cx.simulate_mouse_move(first.center(), None, Modifiers::default());
    cx.run_until_parked();
    let more = cx.debug_bounds("sidebar-server-more-first").unwrap();
    assert_eq!(more.center(), badge.center());
    assert!(cx.debug_bounds("sidebar-server-auto-start-first").is_none());
    assert!(cx.debug_bounds("sidebar-server-more-second").is_none());
    cx.simulate_mouse_move(point(px(600.0), px(400.0)), None, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("sidebar-server-more-first").is_none());
    assert_eq!(
        cx.debug_bounds("sidebar-server-auto-start-first"),
        Some(badge)
    );
    assert_eq!(home_id(&app, cx), home);
}

fn painted_background_right(
    cx: &mut VisualTestContext,
    selector: &'static str,
    color: impl FnOnce(&theme::TinyTheme) -> gpui::Hsla,
) -> gpui::ScaledPixels {
    let center = cx.debug_bounds(selector).unwrap().center();
    cx.update(|window, cx| {
        let background = color(theme::get(cx)).into();
        let center = center.scale(window.scale_factor());
        window
            .painted_quads()
            .into_iter()
            .find(|quad| quad.background == background && quad.bounds.contains(&center))
            .unwrap_or_else(|| panic!("missing painted background for {selector}"))
            .bounds
            .right()
    })
}

#[gpui::test]
fn sidebar_menu_aligns_with_the_painted_hover_background(cx: &mut TestAppContext) {
    for scale in [
        1.0, 1.1, 1.2, 1.25, 1.3, 1.333, 1.4, 1.5, 1.6, 1.75, 1.8, 2.0, 2.5,
    ] {
        let (_app, cx) = sidebar_window(cx);
        cx.update(|window, _| window.set_scale_factor(scale));
        cx.run_until_parked();
        let row = cx.debug_bounds("sidebar-server-first").unwrap();
        cx.simulate_mouse_move(row.center(), None, Modifiers::default());
        cx.run_until_parked();
        let more = cx.debug_bounds("sidebar-server-more-first").unwrap();
        cx.simulate_mouse_move(more.center(), None, Modifiers::default());
        cx.run_until_parked();
        let hover_right = painted_background_right(cx, "sidebar-server-more-first", |theme| {
            theme.foreground.opacity(0.08)
        });
        cx.simulate_click(more.center(), Modifiers::default());
        cx.run_until_parked();
        let menu_right = painted_background_right(cx, "server-context-menu", |theme| {
            theme.context_menu.background
        });
        assert_eq!(menu_right, hover_right, "scale={scale}");
    }
}

#[gpui::test]
fn sidebar_menu_uses_the_scrolled_button_edge_for_different_click_positions(
    cx: &mut TestAppContext,
) {
    let (_app, cx) = sidebar_window(cx);
    cx.simulate_resize(size(px(900.0), px(420.0)));
    cx.run_until_parked();
    let list = cx.debug_bounds("sidebar-servers").unwrap();
    let before = cx.debug_bounds("sidebar-server-third").unwrap();
    cx.simulate_mouse_move(list.center(), None, Modifiers::default());
    cx.simulate_event(gpui::ScrollEvent {
        position: list.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-200.0))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    cx.run_until_parked();
    let row = cx.debug_bounds("sidebar-server-third").unwrap();
    assert!(row.top() < before.top() && list.contains(&row.center()));
    cx.simulate_mouse_move(row.center(), None, Modifiers::default());
    cx.run_until_parked();
    let more = cx.debug_bounds("sidebar-server-more-third").unwrap();
    for x in [more.left() + px(1.0), more.right() - px(1.0)] {
        let position = point(x, more.center().y);
        cx.simulate_mouse_move(position, None, Modifiers::default());
        cx.simulate_click(position, Modifiers::default());
        cx.run_until_parked();
        let menu = cx.debug_bounds("server-context-menu").unwrap();
        assert_eq!(menu.right(), more.right());
        assert!(menu.bottom() <= px(420.0));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-context-menu").is_none());
    }
}

#[gpui::test]
fn sidebar_auto_start_badge_tracks_the_saved_choice_without_hover(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, _| app.cache_save_path = Some(path.clone()));
    let home = home_id(&app, cx);
    assert!(cx.debug_bounds("sidebar-server-auto-start-first").is_some());
    for (action, expected) in [
        ("server-context-menu-自动启动", Some("second")),
        ("server-context-menu-取消自动启动", None),
    ] {
        open_sidebar_menu(cx, "sidebar-server-second", "sidebar-server-more-second");
        click_item(cx, action);
        cx.simulate_mouse_move(point(px(600.0), px(400.0)), None, Modifiers::default());
        cx.executor().advance_clock(Duration::from_millis(350));
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-context-menu").is_none());
        assert!(cx.debug_bounds("sidebar-server-more-second").is_none());
        assert!(cx.debug_bounds("sidebar-server-auto-start-first").is_none());
        assert_eq!(
            cx.debug_bounds("sidebar-server-auto-start-second")
                .is_some(),
            expected.is_some()
        );
        assert_eq!(
            storage::load_or_init_from(&path)
                .unwrap()
                .auto_start_server_id
                .as_deref(),
            expected
        );
        assert_eq!(home_id(&app, cx), home);
    }
}

#[gpui::test]
fn sidebar_menu_targets_the_chosen_server_for_icon_and_connection_edits(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    cx.update(crate::ui::server_icon::tests::stub_previews);
    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, cx| {
        app.cache_save_path = Some(temp.path().join("servers.json"));
        // A page notification overlaps the picker's close button at this size.
        app.push_app_error_notification("网络连接失败", cx);
    });
    let home = home_id(&app, cx);

    open_sidebar_menu(cx, "sidebar-server-second", "sidebar-server-more-second");
    click_item(cx, "server-context-menu-选择图标");
    assert!(cx.debug_bounds("server-icon-picker").is_some());
    app.read_with(cx, |app, _| {
        assert_eq!(
            app.server_feature.icon_picker().unwrap().server_id,
            "second"
        );
    });
    click_item(cx, "close-server-icon-picker");
    assert!(cx.debug_bounds("server-icon-picker").is_none());
    for (row, button, id) in [
        (
            "sidebar-server-second",
            "sidebar-server-more-second",
            "second",
        ),
        ("sidebar-server-first", "sidebar-server-more-first", "first"),
    ] {
        open_sidebar_menu(cx, row, button);
        click_item(cx, "server-context-menu-编辑");
        app.update(cx, |app, cx| {
            let dialog = app.add_server_dialog.clone().unwrap();
            assert_eq!(dialog.read(cx).edit_server_id().as_deref(), Some(id));
            let mut edited = app.server_feature.server(id).unwrap().clone();
            edited.endpoint.address = "edited.example".into();
            app.finish_save_server(dialog, Ok(edited), cx);
        });
        cx.run_until_parked();
        if id == "second" {
            assert_eq!(home_id(&app, cx), home);
        } else {
            assert!(cx.debug_bounds("server-card-first").is_some());
        }
    }
}

#[gpui::test]
fn sidebar_delete_preserves_home_until_the_active_server_is_removed(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, _| app.cache_save_path = Some(path.clone()));
    let home = home_id(&app, cx);
    open_sidebar_menu(cx, "sidebar-server-second", "sidebar-server-more-second");
    click_item(cx, "server-context-menu-删除");
    assert_eq!(home_id(&app, cx), home);
    assert!(cx.debug_bounds("sidebar-server-second").is_none());
    assert_saved_order(&app, cx, &["first", "third"]);

    open_sidebar_menu(cx, "sidebar-server-first", "sidebar-server-more-first");
    click_item(cx, "server-context-menu-删除");
    assert!(cx.debug_bounds("server-card-third").is_some());
    assert_saved_order(&app, cx, &["third"]);
    assert!(
        storage::load_or_init_from(&path)
            .unwrap()
            .auto_start_server_id
            .is_none()
    );
}

#[gpui::test]
fn pressing_the_more_button_does_not_start_a_row_drag(cx: &mut TestAppContext) {
    let (app, cx) = sidebar_window(cx);
    let second = cx.debug_bounds("sidebar-server-second").unwrap();
    cx.simulate_mouse_move(second.center(), None, Modifiers::default());
    cx.run_until_parked();
    let button = cx.debug_bounds("sidebar-server-more-second").unwrap();
    begin_drag(cx, button.center());
    assert!(!cx.update(|_, cx| cx.has_active_drag()));
    drop_at(cx, point(px(600.0), px(400.0)));
    assert_saved_order(&app, cx, &["first", "second", "third"]);
    assert!(cx.debug_bounds("server-context-menu").is_none());
}

#[gpui::test]
fn escape_returns_focus_to_search_after_opening_a_server_form_from_the_sidebar(
    cx: &mut TestAppContext,
) {
    cx.update(crate::ui::editor::Editor::bind_keys);
    let (app, cx) = sidebar_window(cx);
    let home = home_id(&app, cx);
    click_item(cx, "search-section");
    let search = cx.update(|window, cx| window.focused(cx).unwrap());
    for editing in [false, true] {
        if editing {
            open_sidebar_menu(cx, "sidebar-server-second", "sidebar-server-more-second");
            click_item(cx, "server-context-menu-编辑");
        } else {
            click_item(cx, "sidebar-add-server");
        }
        assert!(cx.debug_bounds("server-dialog").is_some());
        assert!(!cx.update(|window, _| search.is_focused(window)));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-dialog").is_none());
        assert!(cx.update(|window, _| search.is_focused(window)));
        assert_eq!(home_id(&app, cx), home);
    }
}

#[gpui::test]
fn adding_from_sidebar_keeps_home_and_appends_to_both_server_lists(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, _| app.cache_save_path = Some(path.clone()));
    let home = home_id(&app, cx);
    let third = cx.debug_bounds("sidebar-server-third").unwrap();
    let add = cx.debug_bounds("sidebar-add-server").unwrap();
    assert_eq!(add.top() - third.bottom(), px(4.0));
    cx.simulate_click(add.center(), Modifiers::default());
    cx.run_until_parked();
    let dialog = app.read_with(cx, |app, cx| {
        let dialog = app.add_server_dialog.clone().expect("shared add dialog");
        assert!(dialog.read(cx).edit_server_id().is_none());
        dialog
    });
    app.update(cx, |app, cx| {
        app.finish_save_server(dialog.clone(), Err(anyhow::anyhow!("test failure")), cx);
        assert!(app.add_server_dialog.is_some());
    });
    assert_eq!(home_id(&app, cx), home);
    assert_saved_order(&app, cx, &["first", "second", "third"]);

    let server = server_cache_with_ids(&["fourth"]).servers.remove(0);
    app.update(cx, |app, cx| app.finish_save_server(dialog, Ok(server), cx));
    cx.run_until_parked();
    assert_eq!(home_id(&app, cx), home);
    assert!(app.read_with(cx, |app, _| app.add_server_dialog.is_none()));
    assert_saved_order(&app, cx, &["first", "second", "third", "fourth"]);
    let fourth = cx.debug_bounds("sidebar-server-fourth").unwrap();
    assert_eq!(fourth.top() - third.bottom(), px(4.0));
    assert_eq!(
        cx.debug_bounds("sidebar-add-server").unwrap().top() - fourth.bottom(),
        px(4.0)
    );
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(saved.servers.last().unwrap().id, "fourth");
    app.update(cx, |app, cx| app.show_servers_page_from_home(cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-card-fourth").is_some());
}

#[gpui::test]
fn sidebar_drag_previews_then_saves_order_without_switching_servers(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let (app, cx) = sidebar_window(cx);
    app.update(cx, |app, _| app.cache_save_path = Some(path.clone()));
    let home = home_id(&app, cx);
    let first = cx.debug_bounds("sidebar-server-first").unwrap();
    let third = cx.debug_bounds("sidebar-server-third").unwrap();
    begin_drag(cx, first.center());
    assert!(cx.update(|_, cx| cx.has_active_drag()));
    for offset in [0.0, 1.0, 2.0] {
        cx.simulate_mouse_move(
            third.center() + point(px(offset), px(0.0)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("sidebar-server-first").unwrap().origin,
            third.origin
        );
        assert_saved_order(&app, cx, &["first", "second", "third"]);
        assert_eq!(home_id(&app, cx), home);
    }
    assert!(!path.exists());
    // The drag must move the current cached record, including updates made mid-drag.
    app.update(cx, |app, _| {
        app.server_feature.test_catalog_mut().servers[0].server_name = Some("Refreshed".into());
        app.server_feature.test_catalog_mut().servers[0].access_token =
            Some("refreshed-token".into());
    });
    drop_at(cx, third.center());
    assert_saved_order(&app, cx, &["second", "third", "first"]);
    assert_eq!(home_id(&app, cx), home);
    assert_eq!(
        cx.debug_bounds("sidebar-server-second").unwrap().origin,
        first.origin
    );
    // Also move an inactive server upward without activating it.
    let third = cx.debug_bounds("sidebar-server-third").unwrap();
    begin_drag(cx, third.center());
    drop_at(cx, first.center());
    assert_saved_order(&app, cx, &["third", "second", "first"]);
    assert_eq!(home_id(&app, cx), home);
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(
        saved
            .servers
            .iter()
            .map(|server| server.id.as_str())
            .collect::<Vec<_>>(),
        ["third", "second", "first"]
    );
    assert_eq!(
        saved.servers[2].access_token.as_deref(),
        Some("refreshed-token")
    );
    assert_eq!(saved.auto_start_server_id.as_deref(), Some("first"));
    app.update(cx, |app, cx| app.show_servers_page_from_home(cx));
    cx.run_until_parked();
    assert_order(&app, cx, &["third", "second", "first"]);
}

#[gpui::test]
fn cancelling_sidebar_drag_or_dropping_on_add_does_not_save_or_open_dialog(
    cx: &mut TestAppContext,
) {
    let (app, cx) = sidebar_window(cx);
    let home = home_id(&app, cx);
    let first = cx.debug_bounds("sidebar-server-first").unwrap();
    let third = cx.debug_bounds("sidebar-server-third").unwrap();
    for cancel in ["escape", "outside", "add"] {
        begin_drag(cx, first.center());
        cx.simulate_mouse_move(
            third.center(),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("sidebar-server-first").unwrap().origin,
            third.origin
        );
        match cancel {
            "escape" => {
                cx.simulate_keystrokes("escape");
                cx.run_until_parked();
                drop_at(cx, third.center());
            }
            "add" => {
                let add = cx.debug_bounds("sidebar-add-server").unwrap();
                drop_at(cx, add.center());
            }
            _ => drop_at(cx, point(px(600.0), px(400.0))),
        }
        assert_saved_order(&app, cx, &["first", "second", "third"]);
        assert_eq!(home_id(&app, cx), home);
        assert_eq!(
            cx.debug_bounds("sidebar-server-first").unwrap().origin,
            first.origin
        );
        app.read_with(cx, |app, _| {
            assert!(app.persistence.pending_settings_error_prefix().is_none());
            assert!(app.add_server_dialog.is_none());
        });
    }
}

#[gpui::test]
fn sidebar_can_scroll_during_drag_and_drop_on_a_previously_hidden_server(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("servers.json");
    let ids = (0..20)
        .map(|index| format!("server-{index}"))
        .collect::<Vec<_>>();
    let cache = server_cache_with_ids(&ids.iter().map(String::as_str).collect::<Vec<_>>());
    let (app, cx) = servers_window_with_cache(cx, cache);
    app.update(cx, |app, cx| {
        app.cache_save_path = Some(path.clone());
        app.open_home_for_server_for_test(app.server_feature.catalog().servers[0].clone(), cx);
    });
    cx.simulate_resize(size(px(1100.0), px(500.0)));
    cx.run_until_parked();
    let home = home_id(&app, cx);
    let list = cx.debug_bounds("sidebar-servers").unwrap();
    let first = cx.debug_bounds("sidebar-server-server-0").unwrap();
    let add = cx.debug_bounds("sidebar-add-server").unwrap();
    assert!(cx.debug_bounds("sidebar-server-server-19").unwrap().top() > list.bottom());
    begin_drag(cx, first.center());
    cx.simulate_event(gpui::ScrollEvent {
        position: first.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-2000.0))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    cx.run_until_parked();
    assert!(cx.update(|_, cx| cx.has_active_drag()));
    assert_eq!(cx.debug_bounds("sidebar-add-server").unwrap(), add);
    let last = cx.debug_bounds("sidebar-server-server-19").unwrap();
    assert!(list.contains(&last.center()));
    drop_at(cx, last.center());
    assert_eq!(home_id(&app, cx), home);
    assert_eq!(cx.debug_bounds("sidebar-add-server").unwrap(), add);
    assert_eq!(
        cx.debug_bounds("sidebar-server-server-0").unwrap().origin,
        last.origin
    );
    let mut expected = ids.iter().skip(1).map(String::as_str).collect::<Vec<_>>();
    expected.push(&ids[0]);
    assert_saved_order(&app, cx, &expected);
    cx.executor().advance_clock(Duration::from_millis(350));
    cx.run_until_parked();
    assert_eq!(
        storage::load_or_init_from(&path)
            .unwrap()
            .servers
            .last()
            .unwrap()
            .id,
        ids[0]
    );
}
