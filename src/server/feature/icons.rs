use super::ServerController;
use crate::{
    effects::{RequestScope, RequestSlot, RequestToken},
    server::{CachedServer, icon::Icon},
};
use anyhow::Result;
use std::sync::Arc;

/// Feature-owned picker data. Opening creates a scope, closing drops it; the
/// GPUI overlay owns only focus, scrolling, editor and preview asset lifetime.
#[derive(Debug)]
pub(super) struct IconPickerState {
    server_id: String,
    query: String,
    icons: Arc<[Icon]>,
    matching_icons: Arc<[usize]>,
    error: Option<String>,
    request: RequestSlot,
    progress: IconProgress,
}

#[derive(Debug)]
enum IconProgress {
    LoadingCatalog,
    Idle,
    Downloading(String),
    Saving(Box<IconRequest>),
}

#[derive(Clone, Debug)]
pub(crate) struct IconRequest {
    pub(crate) url: String,
    pub(crate) token: RequestToken,
}

pub(crate) enum IconDownloadResult {
    Ignored,
    Invalidated,
    Failed,
    Save(Box<CachedServer>),
}

pub(crate) struct IconPickerVm<'a> {
    pub(crate) server_id: &'a str,
    pub(crate) selected_url: Option<&'a str>,
    pub(crate) pending_url: Option<&'a str>,
    pub(crate) query: &'a str,
    pub(crate) icons: &'a Arc<[Icon]>,
    pub(crate) loading: bool,
    pub(crate) matching_icons: &'a Arc<[usize]>,
    pub(crate) error: Option<&'a str>,
}

impl ServerController {
    pub(crate) fn apply_icon_match(&mut self, id: &str, name: &str, url: Option<String>) -> bool {
        let Some(server) = self
            .catalog
            .servers
            .iter_mut()
            .find(|server| server.id == id)
        else {
            return false;
        };
        if server.icon_is_custom
            || server.server_name.as_deref() != Some(name)
            || server.icon_url == url
        {
            return false;
        }
        server.icon_url = url;
        true
    }

    pub(super) fn open_icon_picker(&mut self, id: &str) -> bool {
        if self.icon_picker.is_some() || self.selecting_server_id().is_some() {
            return false;
        }
        let Some(server) = self.catalog.servers.iter().find(|server| server.id == id) else {
            return false;
        };
        self.icon_picker = Some(IconPickerState {
            server_id: server.id.clone(),
            query: String::new(),
            icons: Arc::default(),
            matching_icons: Arc::default(),
            error: None,
            request: RequestSlot::new(RequestScope::ServerIcon, server.workspace_identity()),
            progress: IconProgress::Idle,
        });
        true
    }

    pub(crate) fn icon_picker(&self) -> Option<IconPickerVm<'_>> {
        self.icon_picker.as_ref().map(|picker| IconPickerVm {
            server_id: &picker.server_id,
            selected_url: self
                .server(&picker.server_id)
                .and_then(|server| server.icon_url.as_deref()),
            pending_url: match &picker.progress {
                IconProgress::Idle | IconProgress::LoadingCatalog => None,
                IconProgress::Downloading(url) => Some(url),
                IconProgress::Saving(request) => Some(&request.url),
            },
            query: &picker.query,
            icons: &picker.icons,
            loading: matches!(picker.progress, IconProgress::LoadingCatalog),
            matching_icons: &picker.matching_icons,
            error: picker.error.as_deref(),
        })
    }

    pub(crate) fn begin_icon_catalog(&mut self) -> Option<RequestToken> {
        let picker = self.icon_picker.as_mut()?;
        picker.icons = Arc::default();
        picker.matching_icons = Arc::default();
        picker.error = None;
        picker.progress = IconProgress::LoadingCatalog;
        Some(picker.request.issue())
    }

    pub(crate) fn finish_icon_catalog(
        &mut self,
        token: &RequestToken,
        result: Result<Arc<[Icon]>>,
    ) -> bool {
        let Some(picker) = self.icon_picker.as_mut() else {
            return false;
        };
        if !matches!(picker.progress, IconProgress::LoadingCatalog) || !picker.request.commit(token)
        {
            return false;
        }
        picker.progress = IconProgress::Idle;
        match result {
            Ok(icons) => {
                picker.icons = icons;
                picker.filter_icons();
            }
            Err(error) => picker.error = Some(error.to_string()),
        }
        true
    }

    pub(super) fn search_icons(&mut self, query: String) -> bool {
        let Some(picker) = self.icon_picker.as_mut() else {
            return false;
        };
        let query = query.trim().to_lowercase();
        if picker.query == query {
            return false;
        }
        picker.query = query;
        picker.filter_icons();
        true
    }

    pub(super) fn begin_icon_download(&mut self, index: usize) -> Option<IconRequest> {
        let picker = self.icon_picker.as_mut()?;
        if !matches!(picker.progress, IconProgress::Idle) {
            return None;
        }
        let url = picker.icons.get(index)?.url.clone();
        picker.error = None;
        picker.progress = IconProgress::Downloading(url.clone());
        Some(IconRequest {
            url,
            token: picker.request.issue(),
        })
    }

    pub(crate) fn finish_icon_download(
        &mut self,
        request: &IconRequest,
        commit_download: impl FnOnce() -> Result<()>,
    ) -> IconDownloadResult {
        let Some(picker) = self.icon_picker.as_mut() else {
            return IconDownloadResult::Ignored;
        };
        if !request.token.is_current(&picker.request)
            || !matches!(&picker.progress, IconProgress::Downloading(url) if url == &request.url)
        {
            return IconDownloadResult::Ignored;
        }
        let current = self
            .catalog
            .servers
            .iter()
            .find(|server| server.id == picker.server_id);
        if current.is_none_or(|server| !request.token.is_for(&server.workspace_identity())) {
            picker.request.invalidate();
            picker.progress = IconProgress::Idle;
            return IconDownloadResult::Invalidated;
        }
        picker.request.commit(&request.token);
        match commit_download() {
            Ok(()) => {
                // Counts and any other metadata received during the download
                // must survive the icon save. Never commit the open-time clone.
                let mut server = current.unwrap().clone();
                server.icon_url = Some(request.url.clone());
                server.icon_is_custom = true;
                picker.progress = IconProgress::Saving(Box::new(request.clone()));
                IconDownloadResult::Save(Box::new(server))
            }
            Err(error) => {
                picker.progress = IconProgress::Idle;
                picker.error = Some(format!("选择图标失败：{error}"));
                IconDownloadResult::Failed
            }
        }
    }

    /// Immediate persistence is transactional. A failed save leaves the catalog
    /// unchanged and returns the picker to idle; a success closes its scope.
    pub(crate) fn finish_icon_save(&mut self, request: &IconRequest, result: Result<()>) -> bool {
        let Some(picker) = self.icon_picker.as_mut() else {
            return false;
        };
        if !matches!(&picker.progress, IconProgress::Saving(current) if current.token == request.token)
        {
            return false;
        }
        match result {
            Ok(()) => self.icon_picker = None,
            Err(error) => {
                picker.progress = IconProgress::Idle;
                picker.error = Some(format!("选择图标失败：{error}"));
            }
        }
        true
    }
}

impl IconPickerState {
    fn filter_icons(&mut self) {
        self.matching_icons = self
            .icons
            .iter()
            .enumerate()
            .filter(|(_, icon)| {
                self.query.is_empty() || icon.name.to_lowercase().contains(&self.query)
            })
            .map(|(index, _)| index)
            .collect();
    }
}
