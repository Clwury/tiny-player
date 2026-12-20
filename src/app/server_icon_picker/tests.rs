use crate::theme;
use gpui::{Entity, IntoElement, MouseButton, Render, TestAppContext, px};

use crate::{
    server::{CachedItemCounts, icon::TEST_ICONS},
    storage::{self, ServerCache},
};

use super::*;

fn app(cx: &mut TestAppContext, path: &std::path::Path) -> Entity<TinyApp> {
    cx.update(|cx| {
        theme::init(cx);
        Editor::bind_keys(cx);
    });
    cx.new(|cx| {
        let mut cache = ServerCache::empty();
        cache.servers = ["first", "second"].into_iter().map(|id| {
            serde_json::from_value(serde_json::json!({
                "id": id, "server_name": id,
                "endpoint": {"protocol": "Https", "address": "example.com", "port": 443, "path": ""},
                "username": id, "password": "", "added_at_unix": 0
            })).unwrap()
        }).collect();
        let mut app = TinyApp::new(cache, None, cx);
        app.cache_save_path = Some(path.to_owned());
        app.window_persistence_enabled = false;
        app
    })
}

fn select_icon_request(app: &mut TinyApp, index: usize) -> IconRequest {
    if app.server_feature.icon_picker().unwrap().loading {
        app.server_effects.icon.cancel();
        let token = app.server_feature.begin_icon_catalog().unwrap();
        assert!(
            app.server_feature
                .finish_icon_catalog(&token, Ok(TEST_ICONS.clone()))
        );
    }
    let ServerCommand::DownloadIcon(request) =
        app.server_feature.dispatch(ServerIntent::SelectIcon(index))
    else {
        panic!("icon download expected")
    };
    *request
}

#[gpui::test]
fn automatic_matching_uses_the_configured_catalog_and_keeps_existing_artwork_on_failure(
    cx: &mut TestAppContext,
) {
    use crate::images::server_icons::tests::mock_icon_responses;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("servers.json");
    let app = app(cx, &path);
    let (url, requests) = mock_icon_responses(
        200,
        vec![
            br#"{"icons":[{"name":"first-emby","url":"https://example.com/custom.png"}]}"#.to_vec(),
            b"broken catalog".to_vec(),
        ],
    );
    app.update(cx, |app, _| app.cache.icon_catalog_url = Some(url));
    for _ in 0..2 {
        app.update(cx, |app, cx| app.match_server_icon("first", cx));
        cx.run_until_parked();
        app.update(cx, |app, cx| {
            let first = app.server_feature.server("first").unwrap();
            assert_eq!(
                first.icon_url.as_deref(),
                Some("https://example.com/custom.png")
            );
            assert!(!first.icon_is_custom);
            assert!(
                app.server_feature
                    .server("second")
                    .unwrap()
                    .icon_url
                    .is_none()
            );
            app.flush_scheduled_cache_save(cx);
        });
    }
    assert_eq!(
        requests.join().unwrap().matches("GET /icon.png ").count(),
        2
    );
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(
        saved.servers[0].icon_url.as_deref(),
        Some("https://example.com/custom.png")
    );
}

struct Root(Entity<TinyApp>);

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.0.clone()
    }
}

#[gpui::test]
fn editing_refreshing_and_reopening_fetch_the_current_catalog_and_remember_valid_links(
    cx: &mut TestAppContext,
) {
    use crate::{
        images::server_icons::tests::mock_icon_responses,
        ui::server_icon::tests::{has_preview, stub_previews},
    };
    use gpui::{Modifiers, size};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("servers.json");
    let app = app(cx, &path);
    cx.update(stub_previews);
    let (_, cx) = cx.add_window_view(|_, _| Root(app.clone()));
    cx.simulate_resize(size(px(960.0), px(680.0)));
    let open = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let server = app.server_feature.catalog().servers[0].clone();
                app.open_server_icon_picker(&server, window, cx);
            })
        });
        cx.run_until_parked();
    };
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let position = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(position, Modifiers::default());
        cx.run_until_parked();
    };
    open(cx);
    let first_session = app.read_with(cx, |app, cx| {
        let picker = app.server_icon_picker.as_ref().unwrap();
        assert_eq!(picker.source.read(cx).value(), DEFAULT_CATALOG_URL);
        picker.session
    });
    let icon_url = "https://example.com/same.png";
    let bodies = ["first", "updated", "reopened"].map(|name| {
        serde_json::to_vec(&serde_json::json!({
            "icons": [{"name":name,"url":icon_url}]
        }))
        .unwrap()
    });
    let (url, requests) = mock_icon_responses(200, bodies.into());
    click(cx, "server-icon-source");
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input(&url);
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-loading").is_some());
    assert!(cx.debug_bounds("server-icon-choice-0").is_none());
    app.read_with(cx, |_, cx| {
        assert!(!has_preview(first_session, &TEST_ICONS[0].url, cx))
    });
    cx.executor().advance_clock(CATALOG_DEBOUNCE);
    cx.run_until_parked();
    let session = app.update(cx, |app, cx| {
        assert_eq!(
            app.server_feature.icon_picker().unwrap().icons[0].name,
            "first"
        );
        assert_eq!(app.icon_catalog_url(), url);
        app.flush_scheduled_cache_save(cx);
        app.server_icon_picker.as_ref().unwrap().session
    });
    assert_eq!(
        storage::load_or_init_from(&path)
            .unwrap()
            .icon_catalog_url
            .as_deref(),
        Some(url.as_str())
    );
    assert!(cx.debug_bounds("server-icon-choice-0").is_some());
    assert!(cx.debug_bounds("server-icon-choice-1").is_none());
    click(cx, "refresh-icon-catalog");
    app.read_with(cx, |app, cx| {
        let picker = app.server_icon_picker.as_ref().unwrap();
        assert_ne!(session, picker.session);
        assert!(!has_preview(session, icon_url, cx));
        assert!(has_preview(picker.session, icon_url, cx));
        assert_eq!(
            app.server_feature.icon_picker().unwrap().icons[0].name,
            "updated"
        );
    });
    click(cx, "server-icon-source");
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("file:///invalid");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-source-error").is_some());
    app.read_with(cx, |app, _| assert_eq!(app.icon_catalog_url(), url));
    click(cx, "close-server-icon-picker");
    open(cx);
    app.read_with(cx, |app, cx| {
        let picker = app.server_icon_picker.as_ref().unwrap();
        assert_eq!(picker.source.read(cx).value(), url.as_str());
        assert_eq!(
            app.server_feature.icon_picker().unwrap().icons[0].name,
            "reopened"
        );
    });
    assert_eq!(
        requests.join().unwrap().matches("GET /icon.png ").count(),
        3
    );
    click(cx, "reset-icon-catalog");
    cx.executor().advance_clock(CATALOG_DEBOUNCE);
    cx.run_until_parked();
    app.update(cx, |app, cx| {
        assert_eq!(app.icon_catalog_url(), DEFAULT_CATALOG_URL);
        assert_eq!(
            app.server_feature.icon_picker().unwrap().icons.len(),
            TEST_ICONS.len()
        );
        app.flush_scheduled_cache_save(cx);
    });
    assert!(
        storage::load_or_init_from(&path)
            .unwrap()
            .icon_catalog_url
            .is_none()
    );
}

#[gpui::test]
fn applying_an_icon_updates_only_the_target_and_persists_the_manual_choice(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("servers.json");
    let app = app(cx, &path);
    // Exercise the controller without rendering remote catalog previews.
    let window = cx.add_window(|_, _| gpui::Empty);
    let selected = TEST_ICONS[2].url.clone();
    window
        .update(cx, |_, window, cx| {
            app.update(cx, |app, cx| {
                let previous_focus = cx.focus_handle();
                previous_focus.focus(window, cx);
                let server = app.server_feature.catalog().servers[1].clone();
                app.open_server_icon_picker(&server, window, cx);
                assert!(
                    app.server_icon_picker
                        .as_ref()
                        .unwrap()
                        .focus
                        .is_focused(window)
                );
                let request = select_icon_request(app, 2);
                app.server_feature.test_catalog_mut().servers[1].item_counts =
                    Some(CachedItemCounts {
                        movie_count: 12,
                        series_count: 34,
                    });
                app.finish_select_server_icon(&request, || Ok(()), window, cx);
                assert!(app.server_icon_picker.is_none());
                assert!(previous_focus.is_focused(window));
                assert!(app.server_feature.catalog().servers[0].icon_url.is_none());
                assert!(!app.server_feature.catalog().servers[0].icon_is_custom);
                assert_eq!(
                    app.server_feature.catalog().servers[1].icon_url.as_deref(),
                    Some(selected.as_str())
                );
                assert!(app.server_feature.catalog().servers[1].icon_is_custom);
                assert_eq!(
                    app.server_feature.catalog().servers[1]
                        .item_counts
                        .as_ref()
                        .unwrap()
                        .movie_count,
                    12
                );
            })
        })
        .unwrap();
    let saved = storage::load_or_init_from(&path).unwrap();
    assert_eq!(
        saved.servers[1].icon_url.as_deref(),
        Some(selected.as_str())
    );
    assert!(saved.servers[1].icon_is_custom);
    assert!(saved.servers[0].icon_url.is_none());
}

#[gpui::test]
fn download_and_settings_save_failures_keep_the_original_icon_and_allow_retry(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("servers.json");
    let app = app(cx, &path);
    let window = cx.add_window(|_, _| gpui::Empty);
    window
        .update(cx, |_, window, cx| {
            app.update(cx, |app, cx| {
                let server = app.server_feature.catalog().servers[0].clone();
                app.open_server_icon_picker(&server, window, cx);
                for result in [Err(anyhow::anyhow!("下载失败")), Ok(())] {
                    let request = select_icon_request(app, 0);
                    app.finish_select_server_icon(&request, || result, window, cx);
                    let picker = app.server_feature.icon_picker().unwrap();
                    assert!(picker.error.is_some());
                    assert!(picker.pending_url.is_none());
                    assert!(app.server_feature.catalog().servers[0].icon_url.is_none());
                    assert!(app.cache_snapshot().servers[0].icon_url.is_none());
                    assert!(!app.server_feature.catalog().servers[0].icon_is_custom);
                    // The second completion fails when saving settings, after a valid download.
                    std::fs::write(&path, b"not a directory").unwrap();
                    app.cache_save_path = Some(path.join("servers.json"));
                }
                app.dismiss_server_icon_picker(window, cx);
            })
        })
        .unwrap();
}

#[gpui::test]
fn closed_picker_completions_cannot_change_a_new_picker_or_select_a_server(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("servers.json");
    let app = app(cx, &path);
    let window = cx.add_window(|_, _| gpui::Empty);
    window
        .update(cx, |_, window, cx| {
            app.update(cx, |app, cx| {
                let first = app.server_feature.catalog().servers[0].clone();
                let second = app.server_feature.catalog().servers[1].clone();
                app.open_server_icon_picker(&first, window, cx);
                let old_request = select_icon_request(app, 0);
                app.dismiss_server_icon_picker(window, cx);
                app.open_server_icon_picker(&second, window, cx);
                app.finish_select_server_icon(
                    &old_request,
                    || panic!("stale download"),
                    window,
                    cx,
                );
                assert_eq!(
                    app.server_feature.icon_picker().unwrap().server_id,
                    second.id
                );
                assert!(
                    app.server_feature
                        .catalog()
                        .servers
                        .iter()
                        .all(|server| server.icon_url.is_none())
                );
                app.begin_select_server(&first, cx);
                assert!(app.server_feature.selecting_server_id().is_none());
                assert!(matches!(app.shell.page(), Page::Servers));
                app.dismiss_server_icon_picker(window, cx);
            })
        })
        .unwrap();
    assert!(!path.exists());
}

#[gpui::test]
fn context_menu_opens_a_scrollable_modal_and_dismissal_releases_previews(cx: &mut TestAppContext) {
    use crate::ui::server_icon::tests::{has_preview, stub_previews};
    use gpui::{Modifiers, ScrollStrategy, point, size};

    let directory = tempfile::tempdir().unwrap();
    let app = app(cx, &directory.path().join("servers.json"));
    cx.update(stub_previews);
    let (_, cx) = cx.add_window_view(|_, _| Root(app.clone()));
    cx.simulate_resize(size(px(960.0), px(720.0)));
    cx.run_until_parked();
    let position = cx.debug_bounds("server-card-second").unwrap().center();
    cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    let menu_item = cx
        .debug_bounds("server-context-menu-选择图标")
        .unwrap()
        .center();
    cx.simulate_click(menu_item, Modifiers::default());
    cx.run_until_parked();
    let panel = cx.debug_bounds("server-icon-picker").unwrap();
    assert_eq!(panel.size, size(px(760.0), px(600.0)));
    assert!(cx.debug_bounds("server-context-menu").is_none());
    assert!(cx.debug_bounds("server-icon-choice-0").is_some());
    let session = app.read_with(cx, |app, cx| {
        let picker = app.server_icon_picker.as_ref().unwrap();
        assert_eq!(
            app.server_feature.icon_picker().unwrap().server_id,
            "second"
        );
        assert!(has_preview(picker.session, &TEST_ICONS[0].url, cx));
        picker.session
    });
    // Clicking the panel's own header must not dismiss it.
    cx.simulate_click(
        panel.origin + point(px(30.0), px(30.0)),
        Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-picker").is_some());
    app.update(cx, |app, cx| {
        let last_row = TEST_ICONS.len().div_ceil(7) - 1;
        app.server_icon_picker
            .as_ref()
            .unwrap()
            .scroll
            .scroll_to_item(last_row, ScrollStrategy::Bottom);
        cx.notify();
    });
    cx.run_until_parked();
    let last = format!("server-icon-choice-{}", TEST_ICONS.len() - 1).leak();
    let last_bounds = cx.debug_bounds(last).unwrap();
    assert!(panel.contains(&last_bounds.center()));
    assert!(cx.debug_bounds("server-icon-choice-0").is_none());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-picker").is_none());
    app.read_with(cx, |app, cx| {
        assert!(app.server_icon_picker.is_none());
        assert!(app.server_feature.selecting_server_id().is_none());
        assert!(!has_preview(session, &TEST_ICONS[0].url, cx));
        assert!(!has_preview(session, &TEST_ICONS.last().unwrap().url, cx));
    });
    let reopened = cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let server = app.server_feature.catalog().servers[0].clone();
            app.open_server_icon_picker(&server, window, cx);
            app.server_icon_picker.as_ref().unwrap().session
        })
    });
    assert_ne!(reopened, session);
    cx.run_until_parked();
    let card = cx.debug_bounds("server-card-first").unwrap();
    let position = card.origin + point(px(10.0), px(10.0));
    assert!(
        cx.debug_bounds("server-icon-overlay")
            .unwrap()
            .contains(&position)
    );
    assert!(
        !cx.debug_bounds("server-icon-picker")
            .unwrap()
            .contains(&position)
    );
    for button in [MouseButton::Left, MouseButton::Right] {
        cx.simulate_mouse_down(position, button, Modifiers::default());
        cx.simulate_mouse_up(position, button, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-icon-picker").is_some());
        app.read_with(cx, |app, _| {
            assert_eq!(app.server_icon_picker.as_ref().unwrap().session, reopened);
            assert!(app.open_server_menu.is_none());
            assert!(app.server_feature.selecting_server_id().is_none());
            assert!(matches!(app.shell.page(), Page::Servers));
        });
    }
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-picker").is_none());
}

#[gpui::test]
fn icon_picker_backdrop_follows_the_content_area_when_window_chrome_changes(
    cx: &mut TestAppContext,
) {
    use crate::ui::server_icon::tests::stub_previews;
    use gpui::{Decorations, Tiling, VisualContext as _, size};

    let directory = tempfile::tempdir().unwrap();
    let app = app(cx, &directory.path().join("servers.json"));
    cx.update(stub_previews);
    let (_, cx) = cx.add_window_view(|_, _| Root(app.clone()));
    cx.simulate_resize(size(px(900.0), px(600.0)));
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let server = app.server_feature.catalog().servers[0].clone();
            app.open_server_icon_picker(&server, window, cx);
        })
    });
    let client = Decorations::Client {
        tiling: Tiling::default(),
    };
    for (decorations, fullscreen) in [
        (Decorations::Server, false),
        (client, false),
        (
            Decorations::Client {
                tiling: Tiling::tiled(),
            },
            false,
        ),
        (client, true),
        (client, false),
    ] {
        cx.simulate_window_decorations_change(cx.window_handle(), decorations);
        cx.update(|window, _| {
            if window.is_fullscreen() != fullscreen {
                window.toggle_fullscreen();
                window.refresh();
            }
        });
        cx.run_until_parked();
        let overlay = cx.debug_bounds("server-icon-overlay").unwrap();
        let panel = cx.debug_bounds("server-icon-picker").unwrap();
        let titlebar = cx
            .debug_bounds("app-titlebar")
            .or_else(|| cx.debug_bounds("macos-titlebar"));
        if let Some(bar) = titlebar {
            assert_eq!(overlay.top(), bar.bottom());
            assert_eq!(overlay.left(), bar.left());
            assert_eq!(overlay.right(), bar.right());
        } else {
            assert_eq!(overlay.top(), px(0.0));
        }
        assert_eq!(panel.top(), overlay.top() + px(24.0));
        assert_eq!(panel.bottom(), overlay.bottom() - px(24.0));
        cx.update(|window, cx| {
            let content = crate::app::window_content_size(window);
            assert_eq!(overlay.size.width, content.width);
            assert_eq!(
                overlay.size.height,
                content.height - titlebar.map_or(px(0.0), |bar| bar.size.height)
            );
            // Check the painted backdrop itself, including the two lower window corners.
            let scale = window.scale_factor();
            let mut radii = window_corner_radii(window, cx);
            radii.top_left = px(0.0);
            radii.top_right = px(0.0);
            let quads = window.painted_quads();
            let backdrop = quads
                .iter()
                .filter(|quad| quad.background == theme::get(cx).overlay.into())
                .collect::<Vec<_>>();
            crate::ui::paint::assert_quad_coverage(&backdrop, overlay.scale(scale));
            assert!(
                backdrop
                    .iter()
                    .any(|quad| quad.corner_radii == radii.scale(scale))
            );
        });
    }
    #[cfg(target_os = "linux")]
    {
        let close = cx.debug_bounds("window-control-close").unwrap();
        cx.simulate_click(close.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
    }
}

#[gpui::test]
fn searching_names_resets_scroll_preserves_catalog_indices_and_can_be_cleared(
    cx: &mut TestAppContext,
) {
    use crate::ui::server_icon::tests::stub_previews;
    use gpui::{Modifiers, ScrollStrategy, size};

    let directory = tempfile::tempdir().unwrap();
    let app = app(cx, &directory.path().join("servers.json"));
    cx.update(stub_previews);
    let (_, cx) = cx.add_window_view(|_, _| Root(app.clone()));
    cx.simulate_resize(size(px(960.0), px(680.0)));
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let server = app.server_feature.catalog().servers[1].clone();
            app.open_server_icon_picker(&server, window, cx);
        })
    });
    cx.run_until_parked();
    let panel = cx.debug_bounds("server-icon-picker").unwrap();
    app.update(cx, |app, cx| {
        app.server_icon_picker
            .as_ref()
            .unwrap()
            .scroll
            .scroll_to_item(TEST_ICONS.len().div_ceil(7) - 1, ScrollStrategy::Bottom);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-choice-0").is_none());
    let search = cx.debug_bounds("server-icon-search").unwrap().center();
    cx.simulate_click(search, Modifiers::default());
    cx.simulate_input("  ALPHAtV  ");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-search-empty").is_none());
    assert!(cx.debug_bounds("server-icon-choice-0").is_none());
    let matching: Vec<_> = TEST_ICONS
        .iter()
        .enumerate()
        .filter(|(_, icon)| icon.name.to_lowercase().contains("alphatv"))
        .collect();
    assert!(matching.len() > 1);
    for (index, _) in matching {
        let selector = format!("server-icon-choice-{index}").leak();
        let bounds = cx.debug_bounds(selector).unwrap();
        assert!(panel.contains(&bounds.center()));
    }
    app.read_with(cx, |app, _| {
        assert_eq!(
            app.server_icon_picker
                .as_ref()
                .unwrap()
                .scroll
                .0
                .borrow()
                .base_handle
                .offset()
                .y,
            px(0.0)
        );
    });
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("no-such-icon-name");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-search-empty").is_some());
    cx.simulate_keystrokes("ctrl-a backspace");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-search-empty").is_none());
    assert!(cx.debug_bounds("server-icon-choice-0").is_some());

    let close = cx
        .debug_bounds("close-server-icon-picker")
        .unwrap()
        .center();
    cx.simulate_click(close, Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-picker").is_none());
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let server = app.server_feature.catalog().servers[1].clone();
            app.open_server_icon_picker(&server, window, cx);
        })
    });
    cx.run_until_parked();
    cx.simulate_click(search, Modifiers::default());
    cx.simulate_input("emby");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("server-icon-picker").is_none());
    app.read_with(cx, |app, _| {
        assert!(
            app.server_feature
                .catalog()
                .servers
                .iter()
                .all(|server| server.icon_url.is_none())
        );
        assert!(app.server_feature.selecting_server_id().is_none());
    });
}
