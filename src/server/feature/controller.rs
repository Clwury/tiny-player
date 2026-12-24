use super::{
    catalog::{self, ServerCatalog},
    model::*,
};
use crate::{
    effects::{RequestScope, RequestSlot},
    emby::{ConfirmedLogin, ItemCounts},
    server::{CachedItemCounts, CachedServer},
};
use anyhow::{Result, anyhow};
use std::collections::{HashMap, HashSet};

/// Server feature owns catalog, selection, count requests/results and reorder.
/// UI intents and domain completions enter here; a successful save commits a
/// candidate catalog. The shell retains global configuration and GPUI resources.
#[derive(Debug)]
pub(crate) struct ServerController {
    pub(super) catalog: ServerCatalog,
    pub(super) counts: HashMap<String, ItemCounts>,
    pub(super) counts_failed: HashSet<String>,
    pub(super) counts_refreshed: HashSet<String>,
    pub(super) selection: SelectionState,
    pub(super) selected: Option<String>,
    pub(super) reorder: Option<ReorderState>,
    count_requests: HashMap<String, (RequestSlot, Option<String>)>,
    save_request: Option<RequestSlot>,
    pub(super) icon_picker: Option<super::icons::IconPickerState>,
    pub(super) menu_server_id: Option<String>,
}

/// A synchronous save candidate built only by the controller. Persistence sees
/// an immutable catalog; failed saves drop the candidate without changing state.
/// No asynchronous work may intervene between proposing and persisting it.
pub(crate) struct CatalogChange {
    catalog: ServerCatalog,
}

impl CatalogChange {
    #[cfg(test)]
    pub(super) fn catalog(&self) -> &ServerCatalog {
        &self.catalog
    }
}

impl ServerController {
    pub(crate) fn dispatch(&mut self, intent: ServerIntent) -> ServerCommand {
        let (changed, catalog) = match intent {
            ServerIntent::SelectServer(id) => return self.select(&id),
            ServerIntent::CancelSelection => {
                self.cancel_selection();
                return ServerCommand::Cancelled;
            }
            ServerIntent::ToggleAutoStart(id) => (self.toggle_auto_start(&id), true),
            ServerIntent::ReorderServer {
                server_id,
                target_id,
            } => (self.move_server(&server_id, &target_id), true),
            ServerIntent::BeginReorder(id) => (self.begin_reorder(&id), false),
            ServerIntent::ReorderPreview(index) => (self.preview_reorder(index), false),
            ServerIntent::CommitReorder(commit) => (self.finish_reorder(commit), true),
            ServerIntent::OpenIconPicker(id) => (self.open_icon_picker(&id), false),
            ServerIntent::CloseIconPicker => (self.icon_picker.take().is_some(), false),
            ServerIntent::SearchIcons(query) => (self.search_icons(query), false),
            ServerIntent::OpenMenu(id) => {
                if self.icon_picker.is_some()
                    || self.selecting_server_id() == Some(&id)
                    || !self.catalog.servers.iter().any(|server| server.id == id)
                {
                    return ServerCommand::Ignored;
                }
                self.menu_server_id = Some(id);
                (true, false)
            }
            ServerIntent::CloseMenu => (self.menu_server_id.take().is_some(), false),
            ServerIntent::SelectIcon(index) => {
                return self
                    .begin_icon_download(index)
                    .map_or(ServerCommand::Ignored, |request| {
                        ServerCommand::DownloadIcon(Box::new(request))
                    });
            }
        };
        if !changed {
            ServerCommand::Ignored
        } else if catalog {
            ServerCommand::CatalogChanged
        } else {
            ServerCommand::PreviewChanged
        }
    }
    pub(crate) fn new(catalog: ServerCatalog) -> Self {
        let counts = catalog
            .servers
            .iter()
            .filter_map(|server| {
                server
                    .item_counts
                    .as_ref()
                    .map(|counts| (server.id.clone(), ItemCounts::from(counts)))
            })
            .collect();
        Self {
            catalog,
            counts,
            counts_failed: HashSet::new(),
            counts_refreshed: HashSet::new(),
            selection: SelectionState::Idle,
            selected: None,
            reorder: None,
            count_requests: HashMap::new(),
            save_request: None,
            icon_picker: None,
            menu_server_id: None,
        }
    }

    pub(crate) fn selecting_server_id(&self) -> Option<&str> {
        match &self.selection {
            SelectionState::Authenticating { server_id, .. } => Some(server_id),
            _ => None,
        }
    }

    pub(crate) fn cancel_selection(&mut self) {
        self.selection = SelectionState::Idle;
    }
    pub(crate) fn selection_failed(&mut self) {
        self.selection = SelectionState::Failed;
    }
    pub(crate) fn enter_workspace(&mut self, id: Option<String>) {
        self.cancel_selection();
        self.selected = id;
    }

    pub(crate) fn select(&mut self, id: &str) -> ServerCommand {
        if self.icon_picker.is_some() {
            return ServerCommand::Ignored;
        }
        if self.selected.as_deref() == Some(id) {
            self.cancel_selection();
            return ServerCommand::Cancelled;
        }
        let Some(server) = self
            .catalog
            .servers
            .iter()
            .find(|server| server.id == id)
            .cloned()
        else {
            return ServerCommand::Ignored;
        };
        if self.selecting_server_id() == Some(id) {
            return ServerCommand::Ignored;
        }
        self.cancel_selection();
        ServerCommand::Authenticate(Box::new(self.begin_authentication(server)))
    }

    pub(crate) fn begin_authentication(&mut self, server: CachedServer) -> AuthRequest {
        let mut slot = RequestSlot::new(RequestScope::ServerAuth, server.workspace_identity());
        let token = slot.issue();
        self.selection = SelectionState::Authenticating {
            server_id: server.id.clone(),
            slot: Box::new(slot),
        };
        AuthRequest { server, token }
    }

    pub(crate) fn finish_authentication(
        &mut self,
        request: &AuthRequest,
        result: Result<ServerLogin>,
    ) -> AuthResult {
        let SelectionState::Authenticating { server_id, slot } = &mut self.selection else {
            return AuthResult::Ignored;
        };
        if server_id != &request.server.id || !request.token.is_current(slot) {
            return AuthResult::Ignored;
        }
        let current = self.catalog.servers.iter().find(|current| {
            current.same_account(&request.server)
                && current.access_token == request.server.access_token
                && request.token.is_for(&current.workspace_identity())
        });
        slot.commit(&request.token);
        self.selection = if result.is_err() && current.is_some() {
            SelectionState::Failed
        } else {
            SelectionState::Idle
        };
        let Some(current) = current else {
            return AuthResult::Invalidated;
        };
        match result {
            Ok(ServerLogin::Reused) => AuthResult::Reused(Box::new(current.clone())),
            // Keep the catalog (and every settings snapshot) unchanged until
            // an authenticated response confirms the newly issued token.
            Ok(ServerLogin::SignedIn(server)) => AuthResult::Ready(Ok(server)),
            Err(error) => AuthResult::Ready(Err(error)),
        }
    }

    pub(crate) fn apply_confirmed_login(
        &mut self,
        expected: &CachedServer,
        login: ConfirmedLogin,
    ) -> Option<CachedServer> {
        if self.selected.as_deref() != Some(&expected.id) {
            return None;
        }
        let current = self.catalog.servers.iter_mut().find(|server| {
            server.same_credentials_and_user(expected)
                && server.access_token == expected.access_token
                && (server.server_id == expected.server_id
                    || (expected.server_id.is_none() && server.server_id == login.server_id))
        })?;
        if current.has_auth_session()
            && (current.user_id.as_ref() != Some(&login.user_id)
                || matches!((&current.server_id, &login.server_id), (Some(old), Some(new)) if old != new))
        {
            return None;
        }
        current.user_id = Some(login.user_id);
        current.access_token = Some(login.access_token);
        if let Some(id) = login.server_id {
            current.server_id = Some(id);
        }
        if let Some(name) = login.server_name {
            current.server_name = Some(name);
        }
        Some(current.clone())
    }

    pub(crate) fn apply_system_info(
        &mut self,
        expected: &CachedServer,
        info: crate::emby::PublicSystemInfo,
    ) -> bool {
        let Some(current) = self.catalog.servers.iter_mut().find(|server| {
            server.same_account(expected)
                && server.access_token == expected.access_token
                && server.server_name == expected.server_name
        }) else {
            return false;
        };
        if matches!((&current.server_id, &info.id), (Some(old), Some(new)) if old != new) {
            return false;
        }
        let mut changed = false;
        if current.server_id.is_none()
            && let Some(id) = info.id.filter(|id| !id.trim().is_empty())
        {
            current.server_id = Some(id);
            changed = true;
        }
        if let Some(name) = info.server_name.filter(|name| !name.trim().is_empty()) {
            current.server_name = Some(name);
            changed = true;
        }
        changed
    }

    pub(crate) fn proposed_save(
        &self,
        server: CachedServer,
        editing: bool,
    ) -> Result<(CatalogChange, String)> {
        let mut catalog = self.catalog.clone();
        let id = if editing {
            let id = server.id.clone();
            catalog::update_server_by_id(&mut catalog, server)?;
            id
        } else {
            catalog::upsert_server(&mut catalog, server)
        };
        Ok((CatalogChange { catalog }, id))
    }

    pub(crate) fn prepare_submission(
        &mut self,
        submission: crate::server::AddServerSubmission,
        editing: Option<&str>,
    ) -> Result<SaveRequest> {
        let existing = editing
            .map(|id| {
                self.catalog
                    .servers
                    .iter()
                    .find(|server| server.id == id)
                    .cloned()
                    .ok_or_else(|| anyhow!("服务器不存在"))
            })
            .transpose()?;
        let identity = existing
            .as_ref()
            .map(CachedServer::workspace_identity)
            .unwrap_or_default();
        let mut slot = RequestSlot::new(RequestScope::ServerSave, identity);
        let token = slot.issue();
        self.save_request = Some(slot);
        Ok(SaveRequest {
            submission,
            existing,
            token,
        })
    }

    pub(crate) fn cancel_submission(&mut self) {
        self.save_request = None;
    }

    pub(crate) fn finish_submission(&mut self, request: &SaveRequest) -> bool {
        self.save_request
            .as_mut()
            .is_some_and(|slot| slot.commit(&request.token))
    }

    pub(crate) fn merge_edited_server(&self, server: CachedServer) -> Result<CachedServer> {
        let current = self
            .catalog
            .servers
            .iter()
            .find(|current| current.id == server.id)
            .ok_or_else(|| anyhow!("服务器不存在"))?;
        let display = self
            .catalog
            .servers
            .iter()
            .find(|candidate| {
                candidate.id != server.id
                    && candidate.endpoint == server.endpoint
                    && candidate.username == server.username
            })
            .unwrap_or(current);
        Ok(CachedServer {
            server_id: if display.endpoint == server.endpoint {
                display.server_id.clone()
            } else {
                None
            },
            server_name: display.server_name.clone(),
            icon_url: display.icon_url.clone(),
            icon_is_custom: display.icon_is_custom,
            ..current.clone().with_credentials((&server).into())
        })
    }

    pub(crate) fn proposed_delete(&self, id: &str) -> Option<CatalogChange> {
        let mut catalog = self.catalog.clone();
        catalog::delete_server_by_id(&mut catalog, id).then_some(CatalogChange { catalog })
    }

    pub(crate) fn persist_catalog(
        &mut self,
        change: CatalogChange,
        persist: impl FnOnce(&ServerCatalog) -> Result<()>,
    ) -> Result<()> {
        persist(&change.catalog)?;
        for server in &change.catalog.servers {
            if let Some(old) = self.server(&server.id)
                && !old.same_account(server)
            {
                self.reset_counts(&server.id);
                if server.item_counts.is_none() {
                    self.counts.remove(&server.id);
                }
            }
        }
        self.catalog = change.catalog;
        self.retain_counts();
        Ok(())
    }

    pub(crate) fn toggle_auto_start(&mut self, id: &str) -> bool {
        if !self.catalog.servers.iter().any(|server| server.id == id) {
            return false;
        }
        self.catalog.auto_start_server_id =
            (self.catalog.auto_start_server_id.as_deref() != Some(id)).then(|| id.to_owned());
        true
    }

    pub(crate) fn move_server(&mut self, id: &str, target_id: &str) -> bool {
        let Some(from) = self
            .catalog
            .servers
            .iter()
            .position(|server| server.id == id)
        else {
            return false;
        };
        let Some(to) = self
            .catalog
            .servers
            .iter()
            .position(|server| server.id == target_id)
        else {
            return false;
        };
        if from == to {
            return false;
        }
        let server = self.catalog.servers.remove(from);
        self.catalog.servers.insert(to, server);
        true
    }

    pub(crate) fn begin_reorder(&mut self, id: &str) -> bool {
        let Some(target_index) = self
            .catalog
            .servers
            .iter()
            .position(|server| server.id == id)
        else {
            return false;
        };
        self.reorder = Some(ReorderState {
            server_id: id.into(),
            target_index,
        });
        true
    }
    pub(crate) fn preview_reorder(&mut self, index: usize) -> bool {
        if let Some(reorder) = &mut self.reorder
            && index < self.catalog.servers.len()
            && reorder.target_index != index
        {
            reorder.target_index = index;
            return true;
        }
        false
    }
    pub(crate) fn finish_reorder(&mut self, commit: bool) -> bool {
        let Some(reorder) = self.reorder.take() else {
            return false;
        };
        if commit && let Some(target) = self.catalog.servers.get(reorder.target_index) {
            let target_id = target.id.clone();
            return self.move_server(&reorder.server_id, &target_id);
        }
        false
    }

    pub(crate) fn reset_counts(&mut self, id: &str) {
        self.count_requests.remove(id);
        self.counts_failed.remove(id);
        self.counts_refreshed.remove(id);
    }
    pub(crate) fn counts_loading(&self, id: &str) -> bool {
        self.count_requests.contains_key(id)
    }
    pub(crate) fn begin_counts(&mut self, id: &str) -> Option<CountRequest> {
        let server = self.server(id)?.clone();
        self.begin_session_counts(&server)
    }

    // Initial sign-in can fetch counts concurrently with Home before the
    // token is eligible for the catalog. Delivery still checks the saved login.
    pub(crate) fn begin_session_counts(&mut self, server: &CachedServer) -> Option<CountRequest> {
        let id = server.id.as_str();
        if !server.has_auth_session()
            || self.counts_loading(id)
            || self.counts_failed.contains(id)
            || self.counts_refreshed.contains(id)
        {
            return None;
        }
        let mut slot = RequestSlot::new(
            RequestScope::ServerCounts {
                server_id: id.into(),
            },
            server.workspace_identity(),
        );
        let token = slot.issue();
        // A 401 may rotate the catalog token while this same request retries.
        self.count_requests
            .insert(id.into(), (slot, server.access_token.clone()));
        Some(CountRequest {
            server: server.clone(),
            token,
        })
    }
    pub(crate) fn finish_counts(
        &mut self,
        request: &CountRequest,
        result: Result<ItemCounts>,
    ) -> CountResult {
        let id = &request.server.id;
        let Some((slot, issued_token)) = self.count_requests.get_mut(id) else {
            return CountResult::Ignored;
        };
        if !request.token.is_current(slot)
            || *issued_token != request.server.access_token
            || !self.catalog.servers.iter().any(|current| {
                // A public metadata response can fill an unknown remote ID
                // while this request is active. Edits reset the request slot.
                current.same_credentials_and_user(&request.server)
                    && (request.server.server_id.is_none()
                        || current.server_id == request.server.server_id)
                    && current.has_auth_session()
                    && request.token.is_for(&request.server.workspace_identity())
            })
        {
            return CountResult::Ignored;
        }
        slot.commit(&request.token);
        self.count_requests.remove(id);
        match result {
            Ok(counts) => {
                self.counts_failed.remove(id);
                self.counts_refreshed.insert(id.clone());
                if let Some(server) = self
                    .catalog
                    .servers
                    .iter_mut()
                    .find(|server| server.id == *id)
                {
                    server.item_counts = Some(CachedItemCounts {
                        movie_count: counts.movie_count,
                        series_count: counts.series_count,
                    });
                }
                self.counts.insert(id.clone(), counts);
                CountResult::Saved
            }
            Err(_) => {
                self.counts_failed.insert(id.clone());
                CountResult::Failed
            }
        }
    }
    pub(crate) fn retain_counts(&mut self) {
        self.counts
            .retain(|id, _| self.catalog.servers.iter().any(|server| server.id == *id));
        let ids = self
            .catalog
            .servers
            .iter()
            .filter(|server| server.has_auth_session())
            .map(|server| server.id.clone())
            .collect::<HashSet<_>>();
        self.count_requests.retain(|id, _| ids.contains(id));
        self.counts_failed.retain(|id| ids.contains(id));
        self.counts_refreshed.retain(|id| ids.contains(id));
    }

    #[cfg(test)]
    pub(crate) fn authentication_token(&self) -> Option<crate::effects::RequestToken> {
        if let SelectionState::Authenticating { slot, .. } = &self.selection {
            slot.latest()
        } else {
            None
        }
    }
}
