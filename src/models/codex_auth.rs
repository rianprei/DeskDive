//! ChatGPT Codex OAuth token lifecycle for the `openai-codex` provider.
//!
//! The Codex backend (`chatgpt.com/backend-api/codex`) speaks the Responses
//! API but authenticates with a ChatGPT OAuth access token that expires in
//! about an hour plus a refresh token that **rotates on every refresh**. This
//! module owns that lifecycle: decode the JWT claims, refresh before expiry
//! (single-flight), hand the rotated refresh token back to persist, and derive
//! the workspace headers the backend requires.
//!
//! Additive: only the `openai-codex` provider kind uses this. Existing
//! providers keep their static-key path untouched.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;

use super::ModelError;

pub const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// Honest third-party identity the official endpoint requires.
pub const CODEX_ORIGINATOR: &str = "deskdive";
/// Refresh this long before the access token actually expires (Hermes parity).
pub const REFRESH_SKEW_SECS: u64 = 120;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Decode a JWT payload. The signature is not verified: the token came from
/// OpenAI's auth server over TLS and is only read for `exp` and workspace ids.
pub fn jwt_claims(token: &str) -> Result<Value, ModelError> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| ModelError::Config("Codex access token is not a JWT".into()))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| ModelError::Config("Codex access token payload is not base64url".into()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ModelError::Config("Codex access token claims are not JSON".into()))
}

/// Unix expiry from the `exp` claim, when present.
pub fn jwt_exp(token: &str) -> Option<u64> {
    jwt_claims(token)
        .ok()
        .and_then(|c| c.get("exp").and_then(Value::as_u64))
}

/// Workspace headers the Codex backend derives from the access token JWT. A
/// malformed token yields no headers (surfaces as a 401, never a panic).
pub fn account_headers(access_token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let Ok(claims) = jwt_claims(access_token) else {
        return headers;
    };
    let auth = claims
        .get("https://api.openai.com/auth")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(id) = auth.get("chatgpt_account_id").and_then(Value::as_str) {
        headers.insert("ChatGPT-Account-ID".to_string(), id.to_string());
    }
    let residency = auth
        .get("chatgpt_data_residency")
        .or_else(|| auth.get("chatgpt_compute_residency"))
        .and_then(Value::as_str);
    if let Some(residency) = residency {
        headers.insert(
            "x-openai-internal-codex-residency".to_string(),
            residency.to_string(),
        );
    }
    headers
}

/// A refreshed Codex token pair. The refresh token rotates on every refresh;
/// the new one must replace the stored one or the next refresh fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshedTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

/// Exchange a refresh token for a fresh access token. Errors never carry token
/// material, so they are safe to surface.
pub async fn refresh_tokens(
    client_id: &str,
    refresh_token: &str,
) -> Result<RefreshedTokens, ModelError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| ModelError::Transport(e.to_string()))?;
    let response = client
        .post(CODEX_OAUTH_TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .map_err(|e| ModelError::Transport(format!("Codex token refresh failed: {e}")))?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .map_err(|e| ModelError::Protocol(e.to_string()))?;
    if !status.is_success() {
        let code = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(ModelError::Unavailable(format!(
            "Codex token refresh rejected ({status}): {code}"
        )));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| ModelError::Protocol("Codex refresh missing access_token".into()))?
        .to_string();
    // The backend may keep the same refresh token; when it rotates, persist it.
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(refresh_token)
        .to_string();
    let expires_at = jwt_exp(&access_token).unwrap_or_else(|| {
        now_secs()
            + body
                .get("expires_in")
                .and_then(Value::as_u64)
                .unwrap_or(3600)
    });
    Ok(RefreshedTokens {
        access_token,
        refresh_token,
        expires_at,
    })
}

/// The seed credentials for one Codex account, resolved from the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexCredentials {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix expiry of `access_token`; 0 when unknown (forces a refresh).
    pub expires_at: u64,
}

impl CodexCredentials {
    /// Parse the stored credential blob. The secret store holds one string per
    /// credential; for Codex that string is this JSON object.
    pub fn from_json(raw: &str) -> Result<Self, ModelError> {
        let v: Value = serde_json::from_str(raw)
            .map_err(|_| ModelError::Config("Codex credential is not valid JSON".into()))?;
        let field = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let refresh_token = field("refresh_token");
        if refresh_token.is_empty() {
            return Err(ModelError::Config(
                "Codex credential is missing refresh_token".into(),
            ));
        }
        let client_id = field("client_id");
        Ok(Self {
            client_id: if client_id.is_empty() {
                CODEX_OAUTH_CLIENT_ID.to_string()
            } else {
                client_id
            },
            access_token: field("access_token"),
            refresh_token,
            expires_at: v.get("expires_at").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    /// Serialize for storage, carrying a rotated refresh token forward.
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "client_id": self.client_id,
            "refresh_token": self.refresh_token,
            "access_token": self.access_token,
            "expires_at": self.expires_at,
        })
        .to_string()
    }
}

#[derive(Debug)]
struct Session {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
}

/// Holds one Codex OAuth session: caches a valid access token, refreshes it
/// before expiry under a single-flight lock, and hands the rotated refresh
/// token to `persist`. The synchronous `bearer`/`headers` reads feed the
/// transport seam; `access_token` is the async path that may refresh.
#[derive(Clone)]
pub struct CodexTokenManager {
    client_id: String,
    state: Arc<RwLock<Session>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    persist: Arc<dyn Fn(RefreshedTokens) + Send + Sync>,
}

impl CodexTokenManager {
    pub fn new(
        credentials: CodexCredentials,
        persist: impl Fn(RefreshedTokens) + Send + Sync + 'static,
    ) -> Self {
        Self {
            client_id: credentials.client_id,
            state: Arc::new(RwLock::new(Session {
                access_token: credentials.access_token,
                refresh_token: credentials.refresh_token,
                expires_at: credentials.expires_at,
            })),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            persist: Arc::new(persist),
        }
    }

    fn valid(session: &Session) -> bool {
        !session.access_token.is_empty() && session.expires_at > now_secs() + REFRESH_SKEW_SECS
    }

    /// A valid access token, refreshing (single-flight) when within skew.
    pub async fn access_token(&self) -> Result<String, ModelError> {
        if let Ok(session) = self.state.read() {
            if Self::valid(&session) {
                return Ok(session.access_token.clone());
            }
        }
        let _guard = self.refresh_lock.lock().await;
        // Another caller may have refreshed while this one waited for the lock.
        if let Ok(session) = self.state.read() {
            if Self::valid(&session) {
                return Ok(session.access_token.clone());
            }
        }
        let stale = self
            .state
            .read()
            .map_err(|_| ModelError::Unavailable("Codex token state poisoned".into()))?
            .refresh_token
            .clone();
        let refreshed = refresh_tokens(&self.client_id, &stale).await?;
        (self.persist)(refreshed.clone());
        if let Ok(mut session) = self.state.write() {
            session.access_token = refreshed.access_token.clone();
            session.refresh_token = refreshed.refresh_token;
            session.expires_at = refreshed.expires_at;
        }
        Ok(refreshed.access_token)
    }

    /// Synchronous cached bearer for the transport seam; never refreshes.
    pub fn bearer(&self) -> Option<String> {
        self.state
            .read()
            .ok()
            .filter(|s| !s.access_token.is_empty())
            .map(|s| s.access_token.clone())
    }

    /// Identity + workspace headers for Codex requests.
    pub fn headers(&self) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        headers.insert("originator".to_string(), CODEX_ORIGINATOR.to_string());
        if let Ok(session) = self.state.read() {
            headers.extend(account_headers(&session.access_token));
        }
        headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(payload: Value) -> String {
        let body = serde_json::to_string(&payload).unwrap();
        format!("e.{}.s", URL_SAFE_NO_PAD.encode(body))
    }

    fn claims(exp: u64, account: &str, residency: &str) -> Value {
        serde_json::json!({
            "exp": exp,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account,
                "chatgpt_data_residency": residency,
            }
        })
    }

    #[test]
    fn decodes_exp_and_workspace_claims() {
        let token = jwt(claims(1_900_000_000, "acct-123", "us"));
        assert_eq!(jwt_exp(&token), Some(1_900_000_000));
        let headers = account_headers(&token);
        assert_eq!(
            headers.get("ChatGPT-Account-ID").map(String::as_str),
            Some("acct-123")
        );
        assert_eq!(
            headers
                .get("x-openai-internal-codex-residency")
                .map(String::as_str),
            Some("us")
        );
    }

    #[test]
    fn falls_back_to_compute_residency() {
        let token = jwt(serde_json::json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "a",
                "chatgpt_compute_residency": "eu",
            }
        }));
        let headers = account_headers(&token);
        assert_eq!(
            headers
                .get("x-openai-internal-codex-residency")
                .map(String::as_str),
            Some("eu")
        );
    }

    #[test]
    fn malformed_token_yields_no_headers_and_no_panic() {
        for token in ["", "not-a-jwt", "e.!!!.s", "e.e30=.s"] {
            assert!(account_headers(token).is_empty(), "{token:?}");
        }
        assert_eq!(jwt_exp("garbage"), None);
    }

    #[tokio::test]
    async fn valid_cached_token_is_returned_without_refreshing() {
        let persisted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = persisted.clone();
        let manager = CodexTokenManager::new(
            CodexCredentials {
                client_id: CODEX_OAUTH_CLIENT_ID.into(),
                access_token: jwt(claims(now_secs() + 3600, "acct", "us")),
                refresh_token: "rt".into(),
                expires_at: now_secs() + 3600,
            },
            move |t| sink.lock().unwrap().push(t),
        );
        let token = manager.access_token().await.unwrap();
        assert!(token.starts_with("e."));
        assert!(persisted.lock().unwrap().is_empty(), "no refresh needed");
        assert!(manager.bearer().is_some());
        assert_eq!(
            manager.headers().get("originator").map(String::as_str),
            Some("deskdive")
        );
    }

    #[test]
    fn expired_session_is_not_valid() {
        let session = Session {
            access_token: jwt(claims(now_secs() - 10, "a", "us")),
            refresh_token: "rt".into(),
            expires_at: now_secs() - 10,
        };
        assert!(!CodexTokenManager::valid(&session));
    }
}
