//! The identity mode selector and what each mode opens at startup: headers, store, key.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use super::session::SigningKey;
use super::store::{self, Store, StoreError, User};
use crate::api_server::Request;

pub const IDENTITY_ENV: &str = "CORVETTE_AUTH_IDENTITY";

pub const PREVIOUS_SESSION_KEY_ENV: &str = "CORVETTE_AUTH_PREVIOUS_SESSION_KEY";

pub const COOKIE_NAME: &str = "corvette_session";

const IDLE_MAX_AGE_SECONDS: u64 = 365 * 86_400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IdentityMode {
    Headers,
    HeadersCookie,
    Cookie,
}

impl std::fmt::Display for IdentityMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Headers => f.write_str("headers"),
            Self::HeadersCookie => f.write_str("headers+cookie"),
            Self::Cookie => f.write_str("cookie"),
        }
    }
}

impl IdentityMode {
    /// # Errors
    /// Text naming the key and the allowed values when the value is unknown.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "headers" => Ok(Self::Headers),
            "headers+cookie" => Ok(Self::HeadersCookie),
            "cookie" => Ok(Self::Cookie),
            other => Err(format!(
                "auth.identity={other:?} is not one of headers, headers+cookie, cookie; set {IDENTITY_ENV}"
            )),
        }
    }
}

#[derive(Debug)]
pub struct IdentityState {
    mode: IdentityMode,
    store: Option<Arc<Store>>,
    keys: Arc<Vec<SigningKey>>,
}

impl IdentityState {
    #[must_use]
    pub fn headers() -> Self {
        Self {
            mode: IdentityMode::Headers,
            store: None,
            keys: Arc::new(Vec::new()),
        }
    }

    /// Headers opens nothing; the other modes open the store and key at `dir`.
    /// # Errors
    /// Startup-refusal text naming the directory or key path, or the config key when no folder is set; never a secret.
    pub fn open(mode: IdentityMode, dir: Option<&Path>) -> Result<Self, String> {
        if mode == IdentityMode::Headers {
            return Ok(Self::headers());
        }
        let dir = dir.ok_or_else(|| {
            format!(
                "auth.identity {mode} needs {} naming the store folder",
                store::AUTH_DIR_ENV
            )
        })?;
        let store = Store::open(dir).map_err(|e| e.to_string())?;
        let key = SigningKey::load_or_create(dir).map_err(|e| e.to_string())?;
        Ok(Self {
            mode,
            store: Some(Arc::new(store)),
            keys: Arc::new(vec![key]),
        })
    }

    #[must_use]
    pub fn with_previous_key(mut self, key: SigningKey) -> Self {
        Arc::make_mut(&mut self.keys).push(key);
        self
    }

    #[must_use]
    pub(crate) const fn mode(&self) -> IdentityMode {
        self.mode
    }

    pub(crate) fn users(&self) -> Result<Vec<User>, StoreError> {
        self.store_handle()?.users()
    }

    /// The user store: `Some` in every cookie mode, `None` in headers mode, which opens nothing.
    #[must_use]
    pub fn store(&self) -> Option<&Store> {
        self.store.as_deref()
    }

    fn store_handle(&self) -> Result<&Store, StoreError> {
        self.store.as_deref().ok_or_else(|| {
            StoreError::NotADirectory("no store was opened for this identity mode".to_owned())
        })
    }

    #[must_use]
    pub(crate) fn keys(&self) -> &[SigningKey] {
        &self.keys
    }

    /// Role→camera grants from the store; `admin` and `viewer` fixed at every camera; absent fails closed.
    pub(crate) fn camera_grants(&self) -> Result<Arc<BTreeMap<String, Vec<String>>>, StoreError> {
        let mut grants = self.store_handle()?.roles()?;
        for fixed in ["admin", "viewer"] {
            grants.insert(fixed.to_owned(), Vec::new());
        }
        Ok(Arc::new(grants))
    }
}

#[must_use]
pub(crate) fn header_identity(request: &Request) -> Option<String> {
    request
        .remote_user
        .as_deref()
        .filter(|user| !user.is_empty())
        .map(str::to_owned)
}

#[must_use]
pub(crate) fn session_token(request: &Request) -> Option<String> {
    if let Some(token) = request
        .authorization
        .as_deref()
        .and_then(|header| header.split_at_checked(7))
        .filter(|(prefix, _)| prefix.eq_ignore_ascii_case("bearer "))
        .map(|(_, token)| token.trim())
        .filter(|token| !token.is_empty())
    {
        return Some(token.to_owned());
    }
    request.cookie.as_deref().and_then(|cookie| {
        cookie.split(';').find_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            let token = value.trim();
            (name.trim() == COOKIE_NAME && !token.is_empty()).then(|| token.to_owned())
        })
    })
}

#[must_use]
pub(crate) fn session_cookie_text(token: &str, secure: bool) -> String {
    let mut text = format!(
        "{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={IDLE_MAX_AGE_SECONDS}"
    );
    if secure {
        text.push_str("; Secure");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_identity_value_names_the_key_and_the_allowed_values() {
        for allowed in ["headers", "headers+cookie", "cookie"] {
            assert!(IdentityMode::parse(allowed).is_ok(), "{allowed}");
        }
        let reason = IdentityMode::parse("cookies").expect_err("unknown value");
        assert!(reason.contains("auth.identity"), "{reason}");
        assert!(reason.contains(IDENTITY_ENV), "{reason}");
        assert!(
            reason.contains("headers, headers+cookie, cookie"),
            "{reason}"
        );
    }

    #[test]
    fn headers_mode_opens_nothing_and_naming_no_directory_is_no_error() {
        let state =
            IdentityState::open(IdentityMode::Headers, None).expect("headers opens nothing");
        assert_eq!(state.mode(), IdentityMode::Headers);
        assert!(state.keys().is_empty());
        assert!(state.users().is_err());
    }

    #[test]
    fn cookie_modes_refuse_a_missing_directory_naming_it() {
        let missing = std::env::temp_dir().join("corvette-identity-absent-dir");
        if missing.exists() {
            std::fs::remove_dir_all(&missing).expect("scratch cleanup");
        }
        for mode in [IdentityMode::HeadersCookie, IdentityMode::Cookie] {
            let reason = IdentityState::open(mode, Some(&missing)).expect_err("refused");
            assert!(
                reason.contains(&missing.display().to_string()),
                "{mode}: {reason}"
            );
        }
    }

    #[test]
    fn cookie_modes_refuse_a_directory_that_is_not_a_directory() {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = std::env::temp_dir().join(format!("corvette-identity-not-dir-{id}"));
        std::fs::write(&file, b"x").expect("plain file");
        let reason = IdentityState::open(IdentityMode::Cookie, Some(&file)).expect_err("refused");
        assert!(reason.contains(&file.display().to_string()), "{reason}");
        std::fs::remove_file(&file).expect("cleanup");
    }

    #[test]
    fn cookie_modes_refuse_no_directory_at_all_naming_the_config_key() {
        let reason = IdentityState::open(IdentityMode::Cookie, None).expect_err("refused");
        assert!(reason.contains(store::AUTH_DIR_ENV), "{reason}");
    }

    #[test]
    fn session_token_prefers_bearer_and_falls_back_to_the_cookie() {
        let request = Request {
            method: "GET".to_owned(),
            path: "/x".to_owned(),
            query: String::new(),
            body: Vec::new(),
            body_len: None,
            if_match: None,
            content_type: None,
            range: None,
            remote_user: None,
            remote_role: String::new(),
            authorization: Some("Bearer tok1".to_owned()),
            cookie: Some("other=1; corvette_session=tok2".to_owned()),
            x_forwarded_for: Vec::new(),
            x_forwarded_proto: None,
            roles_override: None,
        };
        assert_eq!(session_token(&request).as_deref(), Some("tok1"));
        let cookie_only = Request {
            authorization: None,
            ..request
        };
        assert_eq!(session_token(&cookie_only).as_deref(), Some("tok2"));
        let nothing = Request {
            authorization: None,
            cookie: None,
            ..cookie_only
        };
        assert_eq!(session_token(&nothing), None);
        let empty_cookie = Request {
            cookie: Some("corvette_session=".to_owned()),
            ..nothing
        };
        assert_eq!(session_token(&empty_cookie), None);
    }

    #[test]
    fn session_token_refuses_a_malformed_bearer_header_without_panicking() {
        let request = Request {
            method: "GET".to_owned(),
            path: "/x".to_owned(),
            query: String::new(),
            body: Vec::new(),
            body_len: None,
            if_match: None,
            content_type: None,
            range: None,
            remote_user: None,
            remote_role: String::new(),
            authorization: Some("Beareré x".to_owned()),
            cookie: Some("corvette_session=fallback".to_owned()),
            x_forwarded_for: Vec::new(),
            x_forwarded_proto: None,
            roles_override: None,
        };
        assert_eq!(
            session_token(&request).as_deref(),
            Some("fallback"),
            "a header split mid-character is no bearer token and falls back to the cookie"
        );
        let short = Request {
            authorization: Some("Bearer".to_owned()),
            ..request
        };
        assert_eq!(session_token(&short).as_deref(), Some("fallback"));
        let empty_bearer = Request {
            authorization: Some("Bearer ".to_owned()),
            cookie: None,
            ..short
        };
        assert_eq!(session_token(&empty_bearer), None);
    }

    #[test]
    fn cookie_text_carries_the_fixed_attributes_and_secure_by_request() {
        let plain = session_cookie_text("tok", false);
        assert_eq!(
            plain,
            "corvette_session=tok; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000"
        );
        assert!(session_cookie_text("tok", true).ends_with("; Secure"));
    }
}
