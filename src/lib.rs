mod app;
mod app_metadata;
mod assets;
mod config;
mod effects;
pub mod emby;
mod home;
mod i18n;
mod images;
mod logging;
mod media;
mod observability;
mod persistence;
pub mod player;
mod search_history;
pub mod server;
mod settings;
mod storage;
mod theme;
mod ui;

use std::rc::Rc;

use app::TinyApp;
use app_metadata::APP_NAME;
use assets::ProjectAssets;
use gpui::{App, AppContext, Application, Bounds, Global, Platform, px, size};
use storage::ServerCache;
use ui::editor::Editor;

const DEFAULT_WINDOW_WIDTH: u32 = 1280;
const DEFAULT_WINDOW_HEIGHT: u32 = 800;
const MIN_WINDOW_WIDTH: u32 = 900;
const MIN_WINDOW_HEIGHT: u32 = 600;

struct TinyPlatform(Rc<dyn Platform>);

impl Global for TinyPlatform {}

pub(crate) fn hide_cursor_until_mouse_moves(cx: &App) {
    if cx.has_global::<TinyPlatform>() {
        cx.global::<TinyPlatform>()
            .0
            .hide_cursor_until_mouse_moves();
    }
}

/// Validate a relocated macOS bundle without opening a window or user data.
#[cfg(target_os = "macos")]
pub fn check_bundle() -> anyhow::Result<()> {
    use gpui::AssetSource;
    let assets = ProjectAssets::new();
    let exe = std::env::current_exe()?;
    let contents = exe
        .parent()
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("missing bundle root"))?;
    anyhow::ensure!(
        exe.ends_with("Contents/MacOS/tiny-player") && contents.join("Info.plist").is_file(),
        "not an app bundle"
    );
    let icon = assets
        .load(app_metadata::APP_ICON_ASSET_PATH)?
        .ok_or_else(|| anyhow::anyhow!("missing bundle icon"))?;
    image::load_from_memory(&icon)?;
    anyhow::ensure!(
        assets.load("icons/play.svg")?.is_some(),
        "missing playback assets"
    );
    let _backend = tiny_playback::FfmpegBackend::new()?;
    println!(
        "Tiny Player {} loaded bundled assets and FFmpeg",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

pub fn run() {
    let _log_guard = logging::init();
    run_with_windows(|cx| {
        #[cfg(target_os = "macos")]
        {
            app::macos::init(cx);
            app::macos::reopen(cx);
        }
        #[cfg(not(target_os = "macos"))]
        open_main_window(cx);
    });
}

/// Launch GPUI with the same platform, assets, theme and key bindings as the app.
/// A standalone playback window can use this without loading saved servers.
pub fn run_with_windows(open_windows: impl FnOnce(&mut App) + 'static) {
    let platform = gpui_platform::current_platform(false);
    let application =
        Application::with_platform(platform.clone()).with_assets(ProjectAssets::new());
    #[cfg(target_os = "macos")]
    application.on_reopen(app::macos::reopen);
    application.run(move |cx| {
        cx.set_global(TinyPlatform(platform));
        theme::init(cx);
        Editor::bind_keys(cx);

        open_windows(cx);
    });
}

fn open_main_window(cx: &mut App) {
    let (cache, startup_error) = match persistence::AppPersistence::load_settings(
        &persistence::FilePersistence::default(),
    ) {
        Ok(cache) => (cache, None),
        Err(error) => (
            ServerCache::empty(),
            Some(format!("加载服务器缓存失败：{error}").into()),
        ),
    };
    theme::set(cache.color_theme, cx);
    let window_size = restored_window_size(&cache);
    // A window saved on an external display must fit after undocking.
    #[cfg(target_os = "macos")]
    let window_size = if let Some(display) = cx.primary_display() {
        let available = display.visible_bounds().size;
        (
            window_size
                .0
                .min((f32::from(available.width) as u32).max(MIN_WINDOW_WIDTH)),
            window_size.1.min(
                (f32::from(available.height) as u32)
                    .saturating_sub(40)
                    .max(MIN_WINDOW_HEIGHT),
            ),
        )
    } else {
        window_size
    };
    let bounds = Bounds::centered(
        None,
        size(px(window_size.0 as f32), px(window_size.1 as f32)),
        cx,
    );

    let main_window = cx.open_window(
        app::app_window_options(
            APP_NAME.into(),
            bounds,
            size(px(MIN_WINDOW_WIDTH as f32), px(MIN_WINDOW_HEIGHT as f32)),
        ),
        |_, cx| cx.new(|cx| TinyApp::new(cache, startup_error, cx)),
    );
    cx.spawn(async move |cx| {
        main_window.await.expect("failed to open the main window");
        cx.update(|cx| {
            cx.activate(true);
            #[cfg(target_os = "macos")]
            app::macos::opened(cx);
        });
    })
    .detach();
}

fn restored_window_size(cache: &ServerCache) -> (u32, u32) {
    cache
        .window_size()
        .map(|window| {
            (
                window.width.max(MIN_WINDOW_WIDTH),
                window.height.max(MIN_WINDOW_HEIGHT),
            )
        })
        .unwrap_or((DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT))
}
