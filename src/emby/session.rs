//! A mounted account shares one refresh attempt across all of its clients.
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, ensure};
use reqwest::{StatusCode, blocking::Response};

use super::{EmbyClient, user::CredentialsRejected};
use crate::server::{AddServerSubmission, CachedServer};

const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);

const TOKEN_REJECTED: &str = "Emby 新令牌被拒绝，已停止自动登录，请重新进入服务器重试";

pub(crate) struct ConfirmedLogin {
    pub(crate) access_token: String,
    pub(crate) user_id: String,
    pub(crate) server_name: Option<String>,
    pub(crate) server_id: Option<String>,
}

pub(crate) enum SessionEvent {
    Confirmed(ConfirmedLogin),
    Rejected(&'static str),
}

pub(super) struct Session {
    account: CachedServer,
    // Login can omit the remote ID. Once learned, require it for all renewals,
    // while the Home page keeps its original immutable workspace identity.
    server_id: OnceLock<String>,
    token: Mutex<Token>,
    // Only callers handling a 401 wait for a login. Reading the token from
    // the UI never waits for network IO.
    login: Mutex<()>,
    changes: async_channel::Sender<SessionEvent>,
}

struct Token {
    // The server may issue the same string twice. Compare the issuance, not
    // the text, when a late response races with a successful refresh.
    value: Arc<str>,
    state: TokenState,
}

enum TokenState {
    Active,
    Refreshing,
    CoolingDown(Instant),
    Rejected(&'static str),
    AwaitingConfirmation { server_name: Option<String> },
}

impl TokenState {
    fn can_refresh(&self, now: Instant) -> bool {
        match self {
            Self::Active => true,
            Self::CoolingDown(until) => now >= *until,
            Self::Rejected(_) | Self::Refreshing | Self::AwaitingConfirmation { .. } => false,
        }
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

fn saved_token(server: &CachedServer) -> Result<&str> {
    server
        .access_token
        .as_deref()
        .ok_or_else(|| anyhow!("Emby 访问令牌缺失，请重新登录服务器"))
}

impl EmbyClient {
    pub(crate) fn start_session(
        &mut self,
        server: &CachedServer,
        reused: bool,
    ) -> async_channel::Receiver<SessionEvent> {
        let (changes, receiver) = async_channel::unbounded();
        self.session = Some(Arc::new(Session {
            account: server.clone(),
            server_id: server
                .server_id
                .clone()
                .map(OnceLock::from)
                .unwrap_or_default(),
            token: Mutex::new(Token {
                value: Arc::from(saved_token(server).expect("authenticated server")),
                state: if reused {
                    TokenState::Active
                } else {
                    TokenState::AwaitingConfirmation {
                        server_name: server.server_name.clone(),
                    }
                },
            }),
            login: Mutex::new(()),
            changes,
        }));
        receiver
    }

    pub(crate) fn end_session(&mut self) {
        self.session = None;
    }

    fn session_for(&self, server: &CachedServer) -> Option<&Session> {
        self.session.as_deref().filter(|session| {
            session.account.same_credentials_and_user(server)
                && (session.account.server_id == server.server_id
                    || session.server_id.get() == server.server_id.as_ref())
        })
    }

    pub(crate) fn has_session_for(&self, server: &CachedServer) -> bool {
        self.session_for(server).is_some()
    }

    pub(crate) fn confirm_server_id(&self, server: &CachedServer, id: &str) -> bool {
        self.session_for(server).is_some_and(|session| {
            let current = session.token.lock().unwrap();
            server.access_token.as_deref() == Some(current.value.as_ref())
                && session.confirm_server_id(id)
        })
    }

    // A failed Home response can reach the UI before the session event.
    pub(crate) fn session_rejection(&self) -> Option<&'static str> {
        match self.session.as_ref()?.token.lock().unwrap().state {
            TokenState::Rejected(reason) => Some(reason),
            _ => None,
        }
    }

    pub(crate) fn access_token(&self, server: &CachedServer) -> Result<String> {
        if let Some(session) = self.session_for(server) {
            return Ok(session.token.lock().unwrap().value.to_string());
        }
        Ok(saved_token(server)?.to_owned())
    }

    pub(super) fn with_access_token(
        &self,
        server: &CachedServer,
        send: impl Fn(&str) -> Result<Response>,
    ) -> Result<Response> {
        let Some(session) = self.session_for(server) else {
            return send(saved_token(server)?);
        };
        let token = session.token.lock().unwrap().value.clone();
        let response = send(&token)?;
        if session.observe(&token, response.status())
            && let Some(replacement) = session.refresh(self, &token)?
        {
            drop(response);
            let retry = send(&replacement)?;
            // Observe the retry too, but never retry the same request twice.
            session.observe(&replacement, retry.status());
            return Ok(retry);
        }
        Ok(response)
    }
}

impl Session {
    // Decide whether this 401 can trigger recovery under the same lock used
    // for confirmation. Only the current issuance may update the saved login.
    fn observe(&self, token: &Arc<str>, status: StatusCode) -> bool {
        let mut active = self.token.lock().unwrap();
        if matches!(active.state, TokenState::Rejected(_)) {
            return false;
        }
        if !Arc::ptr_eq(&active.value, token) {
            return status == StatusCode::UNAUTHORIZED;
        }
        let TokenState::AwaitingConfirmation { server_name } = &mut active.state else {
            return status == StatusCode::UNAUTHORIZED;
        };
        if status.is_success() {
            let login = ConfirmedLogin {
                access_token: token.to_string(),
                user_id: self.account.user_id.clone().expect("authenticated server"),
                server_id: self.server_id.get().cloned(),
                server_name: server_name.take(),
            };
            active.state = TokenState::Active;
            let _ = self.changes.try_send(SessionEvent::Confirmed(login));
        } else if status == StatusCode::UNAUTHORIZED {
            // A freshly issued token was rejected before any request succeeded.
            // Reopening the server starts a new attempt. A timer must not do so.
            active.state = TokenState::Rejected(TOKEN_REJECTED);
            let _ = self
                .changes
                .try_send(SessionEvent::Rejected(TOKEN_REJECTED));
        }
        false
    }

    fn confirm_server_id(&self, id: &str) -> bool {
        self.server_id.get_or_init(|| id.to_owned()) == id
    }

    fn refresh(&self, client: &EmbyClient, rejected: &Arc<str>) -> Result<Option<Arc<str>>> {
        let _login = self.login.lock().unwrap();
        if self.changes.is_closed() {
            return Ok(None);
        }
        {
            let mut active = self.token.lock().unwrap();
            // A request waiting on the login lock may have missed a rejection.
            if matches!(active.state, TokenState::Rejected(_)) {
                return Ok(None);
            }
            if !Arc::ptr_eq(&active.value, rejected) {
                return Ok(Some(active.value.clone()));
            }
            if !active.state.can_refresh(Instant::now()) {
                return Ok(None);
            }
            active.state = TokenState::Refreshing;
        }
        let login = client
            .authenticate_by_name(&AddServerSubmission::from(&self.account))
            .and_then(|auth| {
                let user_id = auth.validated_user_id()?;
                ensure!(
                    self.account.user_id.as_deref() == Some(user_id.as_str())
                        && auth
                            .server_id()
                            .is_none_or(|id| self.confirm_server_id(&id)),
                    CredentialsRejected("Emby 账号已变更，请重新进入服务器")
                );
                Ok(auth)
            });
        let mut active = self.token.lock().unwrap();
        let auth = match login {
            Ok(auth) => auth,
            Err(error) => {
                active.state = if let Some(reason) = error.downcast_ref::<CredentialsRejected>() {
                    let _ = self.changes.try_send(SessionEvent::Rejected(reason.0));
                    TokenState::Rejected(reason.0)
                } else {
                    TokenState::CoolingDown(Instant::now() + REFRESH_COOLDOWN)
                };
                return Err(error);
            }
        };
        if self.changes.is_closed() {
            return Ok(None);
        }
        let server_name = auth.server_name();
        let replacement: Arc<str> = Arc::from(auth.access_token);
        *active = Token {
            value: replacement.clone(),
            state: TokenState::AwaitingConfirmation { server_name },
        };
        Ok(Some(replacement))
    }
}

#[cfg(test)]
mod tests;
