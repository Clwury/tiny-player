use super::{ServerLogin, gateway::ServerGateway};
use crate::server::{AddServerSubmission, CachedServer};
use anyhow::Result;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub(crate) fn prepare_server(
    client: &impl ServerGateway,
    submission: &AddServerSubmission,
    existing: Option<&CachedServer>,
) -> Result<CachedServer> {
    if let Some(existing) = existing {
        return Ok(existing.clone().with_credentials(submission.clone()));
    }
    let info = client.public_system_info(submission)?;
    Ok(CachedServer {
        id: Uuid::new_v4().to_string(),
        endpoint: submission.endpoint.clone(),
        username: submission.username.clone(),
        password: submission.password.clone(),
        user_id: None,
        server_id: info.id,
        server_name: info.server_name,
        icon_url: None,
        icon_is_custom: false,
        access_token: None,
        item_counts: None,
        added_at_unix: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
    })
}

pub(crate) fn authenticate_server(
    client: &impl ServerGateway,
    server: &CachedServer,
) -> Result<ServerLogin> {
    if server.has_auth_session() {
        return Ok(ServerLogin::Reused);
    }
    let submission = AddServerSubmission::from(server);
    let session = client.authenticate_by_name(&submission)?;
    let user_id = session.validated_user_id()?;

    Ok(ServerLogin::SignedIn(Box::new(CachedServer {
        user_id: Some(user_id),
        server_id: session.server_id().or_else(|| server.server_id.clone()),
        server_name: session.server_name(),
        access_token: Some(session.access_token),
        ..server.clone()
    })))
}

pub(crate) fn download_icon(
    images: &impl crate::images::ImageRepository<
        crate::images::ServerIconRequest,
        Image = std::sync::Arc<gpui::RenderImage>,
    >,
    request: &super::IconRequest,
) -> Result<std::sync::Arc<gpui::RenderImage>> {
    images.load(&crate::images::ServerIconRequest {
        url: request.url.clone(),
        load: crate::images::ServerIconLoad::Preview,
    })
}
