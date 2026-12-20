use std::{sync::Arc, time::Duration};

use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Entity, FocusHandle, Subscription,
    UniformListScrollHandle, Window,
};
use uuid::Uuid;

use crate::{
    images::{
        FileImageRepository,
        server_icon_assets::{IconPreviewAsset, clear_icon_previews, reload_server_icon},
        server_icons::PendingIcon,
    },
    server::{
        CachedServer,
        feature::{
            IconDownloadResult, IconRequest, ServerCommand, ServerIntent, effect::download_icon,
        },
        icon::{DEFAULT_CATALOG_URL, Icon, match_icon_url},
    },
    ui::editor::{Editor, EditorEvent},
};

use super::{Page, TinyApp, window_corner_radii};

const CATALOG_DEBOUNCE: Duration = Duration::from_millis(400);

pub(super) struct ServerIconPicker {
    session: Uuid,
    source: Entity<Editor>,
    _source_subscription: Subscription,
    previews: Arc<[Icon]>,
    focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    scroll: UniformListScrollHandle,
    search: Entity<Editor>,
    _search_subscription: Subscription,
}

impl ServerIconPicker {
    pub(super) fn clear_previews(&self, cx: &mut App) {
        clear_icon_previews(
            self.session,
            self.previews.iter().map(|icon| icon.url.as_str()),
            cx,
        );
    }
}

impl TinyApp {
    fn icon_catalog_url(&self) -> &str {
        self.cache
            .icon_catalog_url
            .as_deref()
            .unwrap_or(DEFAULT_CATALOG_URL)
    }

    // Public artwork must never delay or fail an Emby login. Only the latest
    // task for this server can deliver, and manual choices always win.
    pub(super) fn match_server_icon(&mut self, id: &str, cx: &mut Context<Self>) {
        self.server_effects.icon_matches.remove(id);
        let Some(name) = self
            .server_feature
            .server(id)
            .filter(|server| !server.icon_is_custom)
            .and_then(|server| server.server_name.clone())
        else {
            return;
        };
        let url = self.icon_catalog_url().to_owned();
        let server_id = id.to_owned();
        let task = cx.background_spawn(async move {
            let icons = crate::images::server_icons::load_catalog(&url).ok()?;
            let matched = match_icon_url(&name, &icons).map(str::to_owned);
            Some((name, matched))
        });
        let delivery = cx.spawn(async move |app, cx| {
            let result = task.await;
            app.update(cx, |app, cx| {
                app.server_effects.icon_matches.remove(&server_id);
                if let Some((name, matched)) = result
                    && app
                        .server_feature
                        .apply_icon_match(&server_id, &name, matched)
                {
                    app.sync_home_servers(cx);
                    app.schedule_cache_save("保存服务器图标失败", cx);
                    cx.notify();
                }
            })
            .ok();
        });
        self.server_effects
            .icon_matches
            .insert(id.to_owned(), delivery);
    }

    pub(super) fn open_server_icon_picker(
        &mut self,
        server: &CachedServer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_server_menu(window, cx);
        if !matches!(self.shell.page(), Page::Servers | Page::Home(_))
            || self.server_feature.selecting_server_id().is_some()
            || self.add_server_dialog.is_some()
            || self.server_icon_picker.is_some()
        {
            return;
        }
        if !matches!(
            self.server_feature
                .dispatch(ServerIntent::OpenIconPicker(server.id.clone())),
            ServerCommand::PreviewChanged
        ) {
            return;
        }
        let focus = cx.focus_handle();
        let previous_focus = window.focused(cx);
        focus.focus(window, cx);
        let source = cx.new(|cx| {
            Editor::new("图标库链接", cx)
                .default_value(self.icon_catalog_url().to_owned())
                .clearable()
        });
        let source_subscription = cx.subscribe(&source, move |app, editor, event, cx| {
            if app
                .server_icon_picker
                .as_ref()
                .is_some_and(|picker| picker.source == editor)
            {
                app.load_icon_catalog(matches!(event, EditorEvent::Changed), cx);
            }
        });
        let search = cx.new(|cx| Editor::new("搜索图标名称…", cx).search());
        let search_subscription = cx.subscribe(&search, move |app, editor, event, cx| {
            if matches!(event, EditorEvent::Changed)
                && let Some(picker) = app
                    .server_icon_picker
                    .as_mut()
                    .filter(|picker| picker.search == editor)
            {
                picker.scroll = UniformListScrollHandle::new();
                let query = editor.read(cx).value().to_string();
                app.server_feature
                    .dispatch(ServerIntent::SearchIcons(query));
                cx.notify();
            }
        });
        self.server_icon_picker = Some(ServerIconPicker {
            session: Uuid::new_v4(),
            source,
            _source_subscription: source_subscription,
            previews: Arc::default(),
            focus,
            previous_focus,
            scroll: UniformListScrollHandle::new(),
            search,
            _search_subscription: search_subscription,
        });
        self.load_icon_catalog(false, cx);
    }

    fn load_icon_catalog(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let Some(picker) = self.server_icon_picker.as_mut() else {
            return;
        };
        let Some(token) = self.server_feature.begin_icon_catalog() else {
            return;
        };
        picker.clear_previews(cx);
        picker.previews = Arc::default();
        // A new preview session also fences clicks from a retired virtual row.
        picker.session = Uuid::new_v4();
        picker.scroll = UniformListScrollHandle::new();
        let url = picker.source.read(cx).value().trim().to_owned();
        self.server_effects
            .icon
            .replace(cx.spawn(async move |app, cx| {
                if debounce {
                    cx.background_executor().timer(CATALOG_DEBOUNCE).await;
                }
                let source = url.clone();
                let result = cx
                    .background_spawn(
                        async move { crate::images::server_icons::load_catalog(&source) },
                    )
                    .await;
                app.update(cx, |app, cx| {
                    if !app.server_feature.finish_icon_catalog(&token, result) {
                        return;
                    }
                    if let Some(vm) = app.server_feature.icon_picker()
                        && vm.error.is_none()
                        && let Some(picker) = app.server_icon_picker.as_mut()
                    {
                        picker.previews = vm.icons.clone();
                        let custom = (url != DEFAULT_CATALOG_URL).then_some(url);
                        if app.cache.icon_catalog_url != custom {
                            app.server_effects.icon_matches.clear();
                            app.cache.icon_catalog_url = custom;
                            app.schedule_cache_save("保存图标库链接失败", cx);
                        }
                    }
                    cx.notify();
                })
                .ok();
            }));
        cx.notify();
    }

    pub(super) fn dismiss_server_icon_picker(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.server_effects.icon.cancel();
        self.server_feature.dispatch(ServerIntent::CloseIconPicker);
        if let Some(picker) = self.server_icon_picker.take() {
            picker.clear_previews(cx);
            if let Some(focus) = picker.previous_focus {
                focus.focus(window, cx);
            } else {
                window.blur(cx);
            }
            cx.notify();
        }
    }

    fn select_server_icon(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.server_icon_picker.as_ref() else {
            return;
        };
        let ServerCommand::DownloadIcon(request) = self
            .server_feature
            .dispatch(ServerIntent::SelectIcon(index))
        else {
            return;
        };
        let download_request = request.clone();
        let preview = cx
            .fetch_asset::<IconPreviewAsset>(&(picker.session, request.url.clone()))
            .and_then(Result::ok);
        let download = cx.background_spawn(async move {
            let image = match preview {
                Some(image) => image,
                None => download_icon(&FileImageRepository, &download_request)?,
            };
            PendingIcon::from_preview(&download_request.url, &image)
        });
        self.server_effects.icon.replace(cx.spawn_in(
            window,
            async move |app, cx: &mut AsyncWindowContext| {
                let result = download.await;
                app.update_in(cx, |app, window, cx| {
                    app.finish_select_server_icon(
                        &request,
                        || result.and_then(PendingIcon::commit),
                        window,
                        cx,
                    );
                })
                .ok();
            },
        ));
        cx.notify();
    }

    fn finish_select_server_icon(
        &mut self,
        request: &IconRequest,
        commit_download: impl FnOnce() -> anyhow::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let server = match self
            .server_feature
            .finish_icon_download(request, commit_download)
        {
            IconDownloadResult::Ignored => return,
            IconDownloadResult::Invalidated | IconDownloadResult::Failed => {
                self.server_effects.icon.cancel();
                cx.notify();
                return;
            }
            IconDownloadResult::Save(server) => server,
        };
        let result = self.save_server(*server, true).map(|_| ());
        self.server_feature.finish_icon_save(request, result);
        self.server_effects.icon.cancel();
        if self.server_feature.icon_picker().is_none() {
            reload_server_icon(&request.url, cx);
            self.sync_home_servers(cx);
            window.refresh();
            self.dismiss_server_icon_picker(window, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn render_server_icon_picker(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<gpui::AnyElement> {
        use crate::server::view::icon_picker::{
            IconPickerIntent, IconPickerProps, IconPickerSelection, icon_picker,
        };
        let picker = self.server_icon_picker.as_ref()?;
        let vm = self.server_feature.icon_picker()?;
        let session = picker.session;
        let server_id = vm.server_id.to_owned();
        let target_id = server_id.clone();
        let listener = cx.listener(
            move |app: &mut Self, intent: &IconPickerIntent, window, cx| {
                let Some(picker) = app
                    .server_icon_picker
                    .as_ref()
                    .filter(|picker| picker.session == session)
                else {
                    return;
                };
                if !app
                    .server_feature
                    .icon_picker()
                    .is_some_and(|vm| vm.server_id == target_id)
                {
                    return;
                }
                match intent {
                    IconPickerIntent::Close => app.dismiss_server_icon_picker(window, cx),
                    IconPickerIntent::Refresh => app.load_icon_catalog(false, cx),
                    IconPickerIntent::Reset => {
                        picker
                            .source
                            .update(cx, |editor, cx| editor.set_value(DEFAULT_CATALOG_URL, cx));
                    }
                    IconPickerIntent::Select(index) => app.select_server_icon(*index, window, cx),
                }
            },
        );
        Some(icon_picker(
            IconPickerProps {
                session,
                focus: picker.focus.clone(),
                scroll: picker.scroll.clone(),
                search: picker.search.clone(),
                source: picker.source.clone(),
                corners: window_corner_radii(window, cx),
                view: vm,
            },
            std::rc::Rc::new(move |intent, window, cx| listener(&intent, window, cx)),
            move |app: &Self| {
                if !app
                    .server_icon_picker
                    .as_ref()
                    .is_some_and(|picker| picker.session == session)
                {
                    return None;
                }
                let vm = app.server_feature.icon_picker()?;
                (vm.server_id == server_id).then(|| IconPickerSelection {
                    selected_url: vm.selected_url.map(str::to_owned),
                    pending_url: vm.pending_url.map(str::to_owned),
                })
            },
            window,
            cx,
        ))
    }
}

#[cfg(test)]
mod tests;
