//! Native menu bar and Dock lifecycle. AppKit keeps the application running
//! when the last window closes, so a reopen must also work without a root.
use super::TinyApp;
use crate::{
    app_metadata::APP_NAME,
    i18n::{AppLanguage, tr},
    ui::editor,
};
use gpui::{
    App, Global, KeyBinding, Menu, MenuItem, OsAction, SystemMenuType, Window, WindowHandle,
    actions,
};

actions!(
    desktop,
    [
        Preferences,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        ShowMain,
        Close,
        Minimize,
        Zoom,
        FullScreen
    ]
);

#[derive(Default)]
pub(crate) struct Launch {
    opening: bool,
    preferences: bool,
}
impl Global for Launch {}

fn main_window(cx: &App) -> Option<WindowHandle<TinyApp>> {
    cx.windows().into_iter().find_map(|h| h.downcast())
}

fn active(cx: &mut App, action: impl FnOnce(&mut Window) + 'static) {
    if let Some(handle) = cx.active_window() {
        // The window which dispatched the key may still be borrowed.
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, w, _| action(w));
        });
    }
}

pub(crate) fn reopen(cx: &mut App) {
    if !cx.has_global::<Launch>() {
        return;
    }
    if let Some(handle) = main_window(cx) {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
    } else if !cx.global::<Launch>().opening {
        cx.global_mut::<Launch>().opening = true;
        crate::open_main_window(cx);
    }
}

pub(crate) fn opened(cx: &mut App) {
    let state = cx.global_mut::<Launch>();
    state.opening = false;
    if std::mem::take(&mut state.preferences) {
        show_settings(cx);
    }
}

fn show_settings(cx: &mut App) {
    if let Some(main) = main_window(cx) {
        let _ = main.update(cx, |app, _, cx| app.open_settings_window(cx));
    } else {
        cx.global_mut::<Launch>().preferences = true;
        reopen(cx);
    }
}

pub(crate) fn init(cx: &mut App) {
    cx.set_global(Launch::default());
    cx.bind_keys([
        KeyBinding::new("cmd-,", Preferences, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("cmd-alt-h", HideOthers, None),
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-1", ShowMain, None),
        KeyBinding::new("cmd-w", Close, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", FullScreen, None),
    ]);
    cx.on_action(|_: &Preferences, cx| cx.defer(show_settings))
        .on_action(|_: &Hide, cx| cx.hide())
        .on_action(|_: &HideOthers, cx| cx.hide_other_apps())
        .on_action(|_: &ShowAll, cx| cx.unhide_other_apps())
        .on_action(|_: &Quit, cx| cx.quit())
        .on_action(|_: &ShowMain, cx| cx.defer(reopen))
        .on_action(|_: &Close, cx| active(cx, Window::remove_window))
        .on_action(|_: &Minimize, cx| active(cx, |w| w.minimize_window()))
        .on_action(|_: &Zoom, cx| active(cx, |w| w.zoom_window()))
        .on_action(|_: &FullScreen, cx| active(cx, |w| w.toggle_fullscreen()));
    cx.observe_global::<AppLanguage>(install_menus).detach();
    install_menus(cx);
}

fn install_menus(cx: &mut App) {
    use MenuItem as Item;
    cx.set_menus([
        Menu::new(APP_NAME).items([
            Item::action(tr("设置…", cx), Preferences),
            Item::separator(),
            Item::os_submenu(tr("服务", cx), SystemMenuType::Services),
            Item::separator(),
            Item::action(tr("隐藏 Tiny Player", cx), Hide),
            Item::action(tr("隐藏其他应用", cx), HideOthers),
            Item::action(tr("全部显示", cx), ShowAll),
            Item::separator(),
            Item::action(tr("退出 Tiny Player", cx), Quit),
        ]),
        Menu::new(tr("编辑", cx)).items([
            Item::os_action(tr("撤销", cx), editor::Undo, OsAction::Undo),
            Item::os_action(tr("重做", cx), editor::Redo, OsAction::Redo),
            Item::separator(),
            Item::os_action(tr("剪切", cx), editor::Cut, OsAction::Cut),
            Item::os_action(tr("复制", cx), editor::Copy, OsAction::Copy),
            Item::os_action(tr("粘贴", cx), editor::Paste, OsAction::Paste),
            Item::os_action(tr("全选", cx), editor::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new(tr("窗口", cx)).items([
            Item::action(tr("最小化", cx), Minimize),
            Item::action(tr("缩放", cx), Zoom),
            Item::action(tr("切换全屏", cx), FullScreen),
            Item::separator(),
            Item::action(tr("显示主窗口", cx), ShowMain),
            Item::action(tr("关闭窗口", cx), Close),
        ]),
    ]);
    cx.set_dock_menu(vec![
        Item::action(tr("显示主窗口", cx), ShowMain),
        Item::action(tr("设置…", cx), Preferences),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn menus_follow_the_application_language(cx: &mut gpui::TestAppContext) {
        cx.update(init);
        cx.update(|cx| {
            assert_eq!(cx.get_menus().unwrap()[2].name, "窗口");
            assert!(cx.is_action_available(&ShowMain));
            AppLanguage::English.apply(cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(cx.get_menus().unwrap()[2].name, "Window");
        });
    }

    #[gpui::test]
    fn reopen_reuses_main_window_and_settings(cx: &mut gpui::TestAppContext) {
        cx.update(crate::theme::init);
        let (_main, cx) = cx
            .add_window_view(|_, cx| TinyApp::new(crate::storage::ServerCache::empty(), None, cx));
        cx.update(|_, cx| {
            init(cx);
            cx.defer(reopen);
            cx.defer(show_settings);
            cx.defer(show_settings);
        });
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2);
    }
}
