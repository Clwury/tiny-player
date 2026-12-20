use crate::{
    emby::{AuthSession, EmbyClient, ItemCounts, PublicSystemInfo},
    server::{AddServerSubmission, CachedServer},
};
use anyhow::Result;

/// Emby boundary. Domain results only; no GPUI entities, windows or callbacks.
pub(crate) trait ServerGateway: Send + Sync {
    fn public_system_info(&self, submission: &AddServerSubmission) -> Result<PublicSystemInfo>;
    fn authenticate_by_name(&self, submission: &AddServerSubmission) -> Result<AuthSession>;
    fn item_counts(&self, server: &CachedServer) -> Result<ItemCounts>;
}

impl ServerGateway for EmbyClient {
    fn public_system_info(&self, submission: &AddServerSubmission) -> Result<PublicSystemInfo> {
        EmbyClient::public_system_info(self, submission)
    }
    fn authenticate_by_name(&self, submission: &AddServerSubmission) -> Result<AuthSession> {
        EmbyClient::authenticate_by_name(self, submission)
    }
    fn item_counts(&self, server: &CachedServer) -> Result<ItemCounts> {
        EmbyClient::item_counts(self, server)
    }
}
