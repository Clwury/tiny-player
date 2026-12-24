//! Session notifications and background public metadata for the mounted account.
use crate::{app::TinyApp, emby::SessionEvent, server::CachedServer};
use gpui::{AppContext as _, Context};

impl TinyApp {
    pub(super) fn watch_session(
        &mut self,
        mut expected: CachedServer,
        changes: async_channel::Receiver<SessionEvent>,
        cx: &mut Context<Self>,
    ) {
        self.server_effects.session_events = Some(changes.clone());
        let task = cx.spawn(async move |app, cx| {
            while let Ok(event) = changes.recv().await {
                let result = app.update(cx, |app, cx| {
                    let login = match event {
                        SessionEvent::Rejected(message) => {
                            if app.server_effects.pending_entry.is_some() {
                                app.restore_previous_workspace(cx);
                            }
                            app.server_selection_error(message, cx);
                            return None;
                        }
                        SessionEvent::Confirmed(login) => login,
                    };
                    let needs_info = login.server_name.is_none();
                    let updated = app.server_feature.apply_confirmed_login(&expected, login)?;
                    if app
                        .server_effects
                        .pending_entry
                        .as_ref()
                        .is_some_and(|entry| entry.awaiting_sign_in)
                    {
                        app.accept_entry(cx);
                    }
                    app.update_login_metadata(&updated, needs_info, cx);
                    app.schedule_cache_save("保存服务器登录信息失败", cx);
                    Some(updated)
                });
                let Ok(Some(updated)) = result else { break };
                expected = updated;
            }
        });
        self.server_effects.session.replace(task);
    }

    pub(super) fn update_login_metadata(
        &mut self,
        server: &CachedServer,
        needs_info: bool,
        cx: &mut Context<Self>,
    ) {
        self.server_effects.system_info.remove(&server.id);
        if !needs_info {
            self.sync_home_servers(cx);
            self.match_server_icon(&server.id, cx);
            return;
        }
        let Some(client) = self.emby_client.clone() else {
            return;
        };
        let expected = server.clone();
        let submission = server.into();
        let task = cx.background_spawn(async move { client.public_system_info(&submission) });
        let delivery = cx.spawn(async move |app, cx| {
            let info = task.await;
            app.update(cx, |app, cx| {
                app.server_effects.system_info.remove(&expected.id);
                let Ok(info) = info else { return };
                if expected.server_id.is_none()
                    && let Some(id) = info.id.as_deref().filter(|id| !id.trim().is_empty())
                    && !app
                        .emby_client
                        .as_ref()
                        .is_some_and(|client| client.confirm_server_id(&expected, id))
                {
                    return;
                }
                if app.server_feature.apply_system_info(&expected, info) {
                    app.sync_home_servers(cx);
                    app.match_server_icon(&expected.id, cx);
                    app.schedule_cache_save("保存服务器登录信息失败", cx);
                    cx.notify();
                }
            })
            .ok();
        });
        self.server_effects
            .system_info
            .insert(server.id.clone(), delivery);
    }
}
