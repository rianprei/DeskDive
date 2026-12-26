//! Versioned provider settings. Runtime v0.3 routing remains in `models`.

use crate::{
    control::{ActionPacing, ControlConfig, ControlValidation, ExecutionMode},
    desktop::Rect,
    models::{ModelError, ProfileConfig, RoutingConfig},
    review_policy::{Mode as ReviewMode, ReviewPolicy, ReviewPolicyConfig},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub mod credentials;
pub mod legacy;
pub mod memory;
pub mod migrate;
pub mod persist;

pub use credentials::{CredentialsStore, EnvFileStore, SecretSource, SecretValue};
pub use memory::{
    EpochSnapshot, MemoryConfig, MemoryProfileId, MemoryRevision, MemorySnapshot, MemoryStore,
};

pub fn default_config_dir() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".config").join("deskdive"))
}

// These names are single directory entries on every supported platform.
macro_rules! local_id {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String")]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self("default".into())
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if !(1..=48).contains(&value.len())
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    || $crate::config::looks_secret(&value)
                {
                    return Err(concat!("Invalid ", stringify!($name)));
                }
                Ok(Self(value))
            }
        }

        impl std::str::FromStr for $name {
            type Err = &'static str;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }
    };
}
use local_id;

local_id!(SkinId);

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub version: Option<u32>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    pub routing: RoleRoutes,
    #[serde(default)]
    pub control: ControlSettings,
    #[serde(default)]
    pub ui: UiSettings,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub uplinks: BTreeMap<String, UplinkConfig>,
    /// `[review]` ReviewPolicy section. `None` (section absent) keeps
    /// the existing admission gate exactly as it was; `Some` opts in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewPolicyConfig>,
    /// `[click]` autonomous-click gate (frente 7). `None` (section
    /// absent) keeps admission exactly as before; `Some` opts in and
    /// defaults to mode=confirm (every click asks the HUD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub click: Option<ClickSettings>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: Some(1),
            providers: BTreeMap::new(),
            routing: RoleRoutes::default(),
            control: ControlSettings::default(),
            ui: UiSettings::default(),
            memory: MemoryConfig::default(),
            uplinks: BTreeMap::new(),
            review: None,
            click: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QwenRegion {
    #[default]
    Beijing,
    Singapore,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    pub region: Option<QwenRegion>,
    pub workspace_id: Option<String>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub credential_name: Option<String>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    /// Input language for OpenAI-compatible transcription. Omit for provider defaults.
    pub transcription_language: Option<String>,
    /// Vocabulary hint sent as the transcription prompt (e.g. the wake word,
    /// which pt Whisper otherwise hears as a common word).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_prompt: Option<String>,
    pub vision_max_edge: Option<u32>,
    pub vision_detail: Option<String>,
    pub cache: Option<ProviderCacheConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCacheConfig {
    pub prompt_cache_key: Option<String>,
    pub anthropic_breakpoint: Option<bool>,
    pub gemini_prefix: Option<bool>,
    pub cache_prompt: Option<bool>,
    pub id_slot: Option<i32>,
    pub keep_alive: Option<String>,
}

/// A shared provider can serve different models for different roles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum RoleRoute {
    Named(String),
    WithModel { provider: String, model: String },
}

impl From<&str> for RoleRoute {
    fn from(name: &str) -> Self {
        Self::Named(name.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoleRoutes {
    pub speech: RoleRoute,
    pub brain: RoleRoute,
    pub decide: RoleRoute,
    pub motor: RoleRoute,
    pub verify: RoleRoute,
}

impl Default for RoleRoutes {
    fn default() -> Self {
        Self {
            speech: "disabled".into(),
            brain: "disabled".into(),
            decide: "local".into(),
            motor: "direct".into(),
            verify: "os".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlSettings {
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    /// Lowest noise floor (i16 RMS) the local speech-onset gate may assume.
    /// The voiced threshold is 2.8x the floor, so the default 100 needs
    /// speech above ~280 RMS. Lower it (e.g. 30) for quiet microphones in
    /// quiet rooms; the floor still rises with real background noise.
    pub speech_min_floor: Option<u16>,
    pub max_session_micro_usd: Option<u64>,
    pub model_timeout_secs: Option<u64>,
    pub ipc_timeout_secs: Option<u64>,
    pub monitor_id: Option<String>,
    /// Opt-in evdev physical-input monitor on native Wayland (doctor probe).
    pub wayland_monitor: bool,
    pub verify_roi: Option<Rect>,
    pub action_block_enabled: bool,
    pub x11_repeat_key_gap_ms: Option<u64>,
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self {
            execution_mode: ExecutionMode::default(),
            pacing: ActionPacing::default(),
            wake_enabled: false,
            wake_words: Vec::new(),
            early_asr_ms: 150,
            min_silence_ms: 600,
            min_speech_ms: 100,
            speech_min_floor: None,
            max_session_micro_usd: None,
            model_timeout_secs: None,
            ipc_timeout_secs: None,
            monitor_id: None,
            wayland_monitor: false,
            verify_roi: None,
            action_block_enabled: false,
            x11_repeat_key_gap_ms: None,
        }
    }
}

/// `[click]` settings: autonomous clicking is opt-in only. The safe
/// default is `mode = "confirm"`; `allowlist` clicks autonomously
/// only in `allowed_apps`. Kill-switch (checked on every click, no
/// restart): `kill_switch = true`, env `DESKDIVE_CLICK_KILL=1`, or
/// the file `~/.config/deskdive/CLICK_DISABLED`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClickSettings {
    pub mode: ClickModeSetting,
    pub allowed_apps: Vec<String>,
    /// Never autonomous; always Confirm (frente 2 excluded_apps alias).
    pub excluded_apps: Vec<String>,
    /// Added to the built-in denied list (password managers etc.):
    /// the agent never clicks there, not even via Confirm.
    pub denied_apps: Vec<String>,
    pub max_clicks_per_minute: u32,
    pub min_interval_ms: u64,
    pub kill_switch: bool,
    /// Audit JSONL path; absent = ~/.local/state/deskdive/click-audit.jsonl,
    /// empty string disables the file (decisions still gate).
    pub audit_path: Option<String>,
}

impl Default for ClickSettings {
    fn default() -> Self {
        Self {
            mode: ClickModeSetting::Confirm,
            allowed_apps: Vec::new(),
            excluded_apps: Vec::new(),
            denied_apps: Vec::new(),
            max_clicks_per_minute: 10,
            min_interval_ms: 800,
            kill_switch: false,
            audit_path: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickModeSetting {
    #[default]
    Confirm,
    Allowlist,
    AllExceptDenied,
}

impl ClickSettings {
    pub fn gate_config(&self) -> crate::control::click_gate::ClickConfig {
        use crate::control::click_gate::{ClickConfig, ClickMode, builtin_denied};
        let mut denied: Vec<String> = builtin_denied().iter().map(|s| s.to_string()).collect();
        denied.extend(self.denied_apps.iter().cloned());
        ClickConfig {
            mode: match self.mode {
                ClickModeSetting::Confirm => ClickMode::Confirm,
                ClickModeSetting::Allowlist => ClickMode::Allowlist,
                ClickModeSetting::AllExceptDenied => ClickMode::AllExceptDenied,
            },
            kill_switch: self.kill_switch,
            denied_apps: denied,
            excluded_apps: self.excluded_apps.clone(),
            allowed_apps: self.allowed_apps.clone(),
            max_clicks_per_minute: self.max_clicks_per_minute,
            min_interval_ms: self.min_interval_ms,
        }
    }

    pub fn audit_file(&self) -> Option<PathBuf> {
        match &self.audit_path {
            Some(path) if path.is_empty() => None,
            Some(path) => Some(PathBuf::from(path)),
            None => std::env::home_dir()
                .map(|home| home.join(".local/state/deskdive/click-audit.jsonl")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudAnchor {
    TopLeft,
    #[default]
    TopRight,
    MiddleLeft,
    MiddleRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HudStyle {
    Companion,
    #[default]
    Pill,
    TrayOnly,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiSettings {
    pub locale: Option<String>,
    pub hud_scale: Option<f32>,
    pub skin: SkinId,
    pub motion_trail: bool,
    pub hud_anchor: HudAnchor,
    pub hud_style: HudStyle,
    pub onboarding_completed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UplinkKind {
    Acp,
    LocalStream,
    CodexAppServer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UplinkConfig {
    #[serde(default)]
    pub enabled: bool,
    pub kind: UplinkKind,
    pub executable: String,
    #[serde(default)]
    pub argv: Vec<String>,
}

fn invalid(message: &str) -> ModelError {
    ModelError::Config(message.into())
}

fn looks_secret(value: &str) -> bool {
    value
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '='
                        | ':'
                        | '#'
                        | '?'
                        | '&'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '\''
                        | '"'
                        | ','
                        | ';'
                        | '`'
                )
        })
        .any(|part| {
            let part = part.to_ascii_lowercase();
            part == "bearer"
                || [
                    "sk-",
                    "sk_live_",
                    "sk_test_",
                    "ghp_",
                    "github_pat_",
                    "xoxb-",
                    "aiza",
                    "eyj",
                ]
                .iter()
                .any(|prefix| part.starts_with(prefix))
        })
}

fn reference(name: &str, env: bool) -> Result<(), ModelError> {
    if name.is_empty()
        || looks_secret(name)
        || (env && name.starts_with(|c: char| c.is_ascii_digit()))
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || (!env && matches!(b, b'.' | b'-')))
    {
        return Err(invalid(
            "Expected a credential reference, never a literal secret",
        ));
    }
    Ok(())
}

pub const PROVIDER_KINDS: [&str; 16] = [
    "openai-compat",
    "openai-responses",
    "openai-codex",
    "anthropic",
    "deepseek-chat",
    "gemini-live",
    "gemini-http",
    "qwen-omni-realtime",
    "ollama",
    "sglang-omni",
    "systemone",
    "openai-decisions",
    "openai-transcribe",
    "openai-grounding",
    "vla-msgpack",
    "aggregate",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelEdit {
    Add {
        name: String,
        provider: ProviderConfig,
    },
    Edit {
        original: String,
        name: String,
        provider: ProviderConfig,
    },
    Remove {
        name: String,
    },
    Bind {
        role: String,
        route: RoleRoute,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ok,
    AuthRequired,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStage {
    Endpoint,
    Dns,
    Tcp,
    Tls,
    Http,
    Websocket,
    Timeout,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderProbeResult {
    pub status: ProbeStatus,
    pub latency_ms: Option<u64>,
    pub stage: ProbeStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

pub fn effective_model_id(provider: &ProviderConfig) -> Option<&str> {
    crate::models::Catalog::builtin().effective_model(provider)
}

impl ProviderConfig {
    pub fn supports_role(&self, role: &str) -> bool {
        crate::models::CapabilityRole::from_name(role)
            .is_some_and(|r| crate::models::Catalog::builtin().supports_role(self, r))
    }

    pub fn profile(&self) -> ProfileConfig {
        let adapter = if let Some(proto) = self.protocol.as_deref()
            && let Some(wire) = crate::models::WireProtocol::from_name(proto)
        {
            wire.profile_adapter()
        } else {
            match self.kind.as_str() {
                "openai" | "openai-compatible" | "llama.cpp" | "llama-cpp" | "llamacpp"
                | "vllm" | "vllm-omni" | "sglang" | "seppia" | "strata" => "openai-compat",
                "sglang-omni" => "sglang-omni",
                "deepseek" => "deepseek-chat",
                "gemini" => {
                    if self
                        .endpoint
                        .as_deref()
                        .and_then(|url| url::Url::parse(url).ok())
                        .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
                    {
                        "gemini-http"
                    } else {
                        "gemini-live"
                    }
                }
                "whisper" => "openai-transcribe",
                "dexter" => "vla-msgpack",
                "vlx" | "opencode" | "opencode-systemone" => "systemone",
                kind => kind,
            }
        };
        let engine = crate::models::EnginePresetId::from_kind(self.kind.trim());
        ProfileConfig {
            adapter: adapter.into(),
            model: self.model.clone(),
            cache: self.cache.clone(),
            endpoint: if self.endpoint.is_none() && engine.is_known_local_engine() {
                crate::models::Catalog::builtin()
                    .resolve_protocol(self)
                    .and_then(|protocol| {
                        crate::models::catalog::resolve_endpoint(self, engine, protocol)
                    })
                    .ok()
                    .map(|endpoint| endpoint.0)
            } else if adapter == "qwen-omni-realtime" {
                crate::models::brain::qwen_omni_realtime::endpoint(self)
            } else {
                self.endpoint.clone()
            },
            api_key_env: self.api_key_env.clone(),
            thinking: self.thinking,
            reasoning_effort: self.reasoning_effort.clone(),
            voice: None,
            headers: self.headers.clone(),
            transcription_language: self.transcription_language.clone(),
            transcription_prompt: self.transcription_prompt.clone(),
        }
    }

    fn validate_headers(&self) -> Result<(), ModelError> {
        use reqwest::header::{HeaderName, HeaderValue};
        const RESERVED: [&str; 10] = [
            "authorization",
            "proxy-authorization",
            "x-api-key",
            "x-goog-api-key",
            "content-type",
            "content-length",
            "transfer-encoding",
            "connection",
            "upgrade",
            "host",
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (name, value) in &self.headers {
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| invalid("Invalid provider header name"))?;
            if RESERVED.contains(&header.as_str()) {
                return Err(invalid("Provider header is managed by DeskDive"));
            }
            if !seen.insert(header.as_str().to_owned()) {
                return Err(invalid("Duplicate provider header name"));
            }
            if looks_secret(value) {
                return Err(invalid("Remove literal credentials from provider headers"));
            }
            if value.trim().is_empty() || HeaderValue::from_str(value).is_err() {
                return Err(invalid("Invalid provider header value"));
            }
        }
        Ok(())
    }

    fn validate_references(&self) -> Result<(), ModelError> {
        if let Some(name) = &self.api_key_env {
            reference(name, true)?;
        }
        if let Some(name) = &self.credential_name {
            reference(name, false)?;
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), ModelError> {
        let cache = self.cache.as_ref();
        if [
            Some(self.kind.as_str()),
            self.protocol.as_deref(),
            self.workspace_id.as_deref(),
            self.model.as_deref(),
            self.endpoint.as_deref(),
            self.reasoning_effort.as_deref(),
            self.vision_detail.as_deref(),
            cache.and_then(|c| c.prompt_cache_key.as_deref()),
            cache.and_then(|c| c.keep_alive.as_deref()),
        ]
        .into_iter()
        .flatten()
        .any(looks_secret)
        {
            return Err(invalid("Remove literal credentials from provider settings"));
        }
        self.validate_references()?;
        self.validate_headers()?;
        if self.transcription_language.is_some() {
            self.profile().transcription_hint()?;
        }
        if self.kind.trim().is_empty()
            || self.model.as_ref().is_some_and(|s| s.trim().is_empty())
            || self.vision_max_edge == Some(0)
        {
            return Err(invalid("Invalid provider kind, model or vision size"));
        }
        if let Some(protocol) = self.protocol.as_deref()
            && (protocol.trim().is_empty()
                || crate::models::WireProtocol::from_name(protocol).is_none())
        {
            return Err(invalid("Unsupported wire protocol"));
        }
        if let Some(endpoint) = &self.endpoint {
            let url = url::Url::parse(endpoint).map_err(|_| invalid("Invalid endpoint"))?;
            if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(invalid(
                    "Expected HTTP(S) or WS(S) endpoint without credentials, query or fragment",
                ));
            }
        }
        Ok(())
    }
}

impl RoleRoutes {
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &RoleRoute)> {
        [
            ("speech", &self.speech),
            ("brain", &self.brain),
            ("decide", &self.decide),
            ("motor", &self.motor),
            ("verify", &self.verify),
        ]
        .into_iter()
    }
}

impl RoleRoute {
    pub fn provider(&self) -> &str {
        match self {
            Self::Named(name) | Self::WithModel { provider: name, .. } => name,
        }
    }
}

/// Runtime-only. The provider keeps its credential references, never the value.
#[derive(Debug)]
pub struct ResolvedRole {
    pub provider: ProviderConfig,
    pub credential: Option<SecretValue>,
    pub source: SecretSource,
    pub timeout: Duration,
}

/// Keep unversioned v0.3 profiles and v1-only sections on the same parser
/// regardless of whether the caller needs the full app or only the routes.
pub(crate) fn is_v1(doc: &toml_edit::DocumentMut) -> bool {
    !doc.contains_key("profiles")
        && !doc.contains_key("verify_roi")
        && ([
            "version",
            "providers",
            "control",
            "ui",
            "memory",
            "uplinks",
            "review",
            "click",
        ]
        .iter()
        .any(|key| doc.contains_key(key))
            || doc
                .get("routing")
                .and_then(toml_edit::Item::as_table_like)
                .is_some_and(|routing| routing.contains_key("decide")))
}

impl AppConfig {
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ModelError> {
        let source = fs::read_to_string(path)
            .map_err(|e| invalid(&format!("Cannot read configuration ({})", e.kind())))?;
        Self::from_toml_str(&source)
    }

    pub fn from_toml_str(source: &str) -> Result<Self, ModelError> {
        let doc = source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| invalid("Invalid configuration TOML"))?;
        if !is_v1(&doc) {
            return legacy::normalize_v03(&RoutingConfig::from_toml_str(source)?);
        }
        let mut config: Self =
            toml::from_str(source).map_err(|_| invalid("Invalid configuration fields"))?;
        config.version.get_or_insert(1);
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        if self.version.is_some_and(|v| v != 1) {
            return Err(invalid("Unsupported configuration version"));
        }
        // A bad [review] section fails the load, never silently drops
        // a denied/excluded rule the user wrote.
        if let Some(review) = &self.review {
            ReviewPolicy::from_config(review.clone())
                .map_err(|e| invalid(&format!("Invalid review policy: {e}")))?;
        }
        ControlValidation::model_timeout_secs(self.control.model_timeout_secs)
            .map_err(|_| invalid("model_timeout_secs must be positive"))?;
        if self.control.ipc_timeout_secs == Some(0) {
            return Err(invalid("ipc_timeout_secs must be positive"));
        }
        if self
            .control
            .verify_roi
            .is_some_and(|r| r.width == 0 || r.height == 0)
            || self.ui.hud_scale.is_some_and(|s| !s.is_finite() || s <= 0.)
        {
            return Err(invalid(
                "Verification dimensions and HUD scale must be positive",
            ));
        }
        if self.control.monitor_id.as_deref().is_some_and(looks_secret)
            || self.ui.locale.as_deref().is_some_and(looks_secret)
            || self
                .control
                .wake_words
                .iter()
                .any(|word| looks_secret(word))
        {
            return Err(invalid("Remove literal credentials from settings"));
        }
        if self.control.wake_enabled && self.control.wake_words.is_empty()
            || self
                .control
                .wake_words
                .iter()
                .any(|word| word.trim().is_empty())
            || self.control.early_asr_ms > self.control.min_silence_ms
            || self.control.min_speech_ms == 0
            || self
                .control
                .speech_min_floor
                .is_some_and(|floor| floor == 0 || floor > 360)
        {
            return Err(invalid("Invalid wake words or speech timing"));
        }
        for (name, uplink) in &self.uplinks {
            if name.trim().is_empty()
                || uplink.executable.trim().is_empty()
                || [name, &uplink.executable]
                    .into_iter()
                    .chain(&uplink.argv)
                    .any(|s| s.contains(['\0', '\r', '\n']) || looks_secret(s))
            {
                return Err(invalid("Invalid uplink name, executable or arguments"));
            }
        }
        for (name, provider) in &self.providers {
            if name.trim().is_empty() || looks_secret(name) {
                return Err(invalid("Invalid provider name"));
            }
            provider.validate()?;
        }
        crate::models::RoutePlan::resolve(self, &crate::models::Catalog::builtin())?;
        Ok(())
    }

    /// Validated runtime policy, or `None` when `[review]` is absent
    /// (the admission gate then behaves exactly as before). Configs
    /// loaded from disk are validated in `validate`; a hand-built
    /// invalid section fails closed to deny-all instead of silently
    /// dropping the user's denied/excluded rules.
    pub fn review_policy(&self) -> Option<ReviewPolicy> {
        self.review.clone().map(|review| {
            ReviewPolicy::from_config(review).unwrap_or_else(|_| {
                ReviewPolicy::from_config(ReviewPolicyConfig {
                    default_mode: ReviewMode::Deny,
                    ..ReviewPolicyConfig::default()
                })
                .expect("deny-all review policy is valid")
            })
        })
    }

    pub fn active_provider(
        &self,
        role: &str,
        route: &RoleRoute,
    ) -> Result<Option<ProviderConfig>, ModelError> {
        let name = route.provider();
        if matches!(
            (role, name),
            (_, "disabled")
                | ("speech", "passthrough")
                | ("decide", "local")
                | ("motor", "direct")
                | ("verify", "os")
        ) {
            return match route {
                RoleRoute::Named(_) => Ok(None),
                _ => Err(invalid("Built-in routes do not accept model overrides")),
            };
        }
        let mut provider = self
            .providers
            .get(name)
            .ok_or_else(|| invalid("Route refers to an unknown provider"))?
            .clone();
        if let RoleRoute::WithModel { model, .. } = route {
            provider.model = Some(model.clone());
        }
        provider.validate()?;
        if provider.protocol.is_none()
            && matches!(
                (role, provider.kind.as_str()),
                (_, "disabled")
                    | ("speech", "passthrough")
                    | ("decide", "local")
                    | ("motor", "direct")
                    | ("verify", "os")
            )
        {
            return match route {
                RoleRoute::Named(_) => Ok(Some(provider)),
                _ => Err(invalid("Built-in routes do not accept model overrides")),
            };
        }
        let role_kind = crate::models::CapabilityRole::from_name(role)
            .ok_or_else(|| invalid("Unknown role"))?;
        let resolved =
            crate::models::Catalog::builtin().resolve_provider(name, &provider, role_kind)?;
        provider.endpoint = Some(resolved.endpoint.0);
        Ok(Some(provider))
    }

    pub fn resolve_role(
        &self,
        role: &str,
        store: &dyn CredentialsStore,
    ) -> Result<Option<ResolvedRole>, ModelError> {
        self.validate()?;
        let (_, route) = self
            .routing
            .iter()
            .find(|(key, _)| *key == role)
            .ok_or_else(|| invalid("Unknown role"))?;
        let Some(provider) = self.active_provider(role, route)? else {
            return Ok(None);
        };
        let (credential, source) = store.resolve(&provider)?;
        let timeout = self
            .control
            .model_timeout_secs
            .map(Duration::from_secs)
            .unwrap_or_else(|| ControlConfig::default().model_timeout);
        Ok(Some(ResolvedRole {
            provider,
            credential,
            source,
            timeout,
        }))
    }
}

// Public fields can be edited after parsing. Check again at the persistence boundary.
impl Serialize for AppConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::{ser::Error, ser::SerializeStruct};
        self.validate().map_err(S::Error::custom)?;
        let fields = 7 + usize::from(self.review.is_some());
        let mut state = serializer.serialize_struct("AppConfig", fields)?;
        state.serialize_field("version", &self.version)?;
        state.serialize_field("providers", &self.providers)?;
        state.serialize_field("routing", &self.routing)?;
        state.serialize_field("control", &self.control)?;
        state.serialize_field("ui", &self.ui)?;
        state.serialize_field("memory", &self.memory)?;
        state.serialize_field("uplinks", &self.uplinks)?;
        if let Some(review) = &self.review {
            state.serialize_field("review", review)?;
        }
        state.end()
    }
}

#[cfg(test)]
mod review_config_tests {
    use super::*;
    use crate::review_policy::{ActionKind, ActionRequest, AppIdentity, Verdict};

    #[test]
    fn absent_review_section_means_no_policy_and_no_serialized_section() {
        // Zero-change contract: without [review] the gate is never
        // consulted, and saving must not invent the section.
        let app = AppConfig::from_toml_str("version = 1\n[routing]\n").unwrap();
        assert_eq!(app.review, None);
        assert!(app.review_policy().is_none());
        let saved = toml::to_string(&app).unwrap();
        assert!(!saved.contains("review"), "{saved}");
        assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), app);
        assert!(AppConfig::default().review_policy().is_none());
    }

    #[test]
    fn present_review_section_parses_validates_and_roundtrips() {
        let source = "version = 1\n[routing]\n[review]\ndefault = \"confirm\"\n".to_owned()
            + "denied_apps = [\"keepassxc\"]\nexcluded_apps = [\"signal\"]\n"
            + "[review.actions]\nclick = \"auto\"\nshell = \"deny\"\n"
            + "[review.apps]\nfirefox = \"auto\"\n"
            + "[review.app_actions.firefox]\ntype_text = \"confirm\"\n";
        let app = AppConfig::from_toml_str(&source).unwrap();
        let policy = app.review_policy().expect("[review] present");
        assert_eq!(
            policy
                .evaluate(&ActionRequest::click(AppIdentity::new("keepassxc")))
                .verdict,
            Verdict::Deny
        );
        assert!(policy.is_excluded(&AppIdentity::new("signal")));
        assert_eq!(
            policy
                .evaluate(&ActionRequest::new(
                    ActionKind::Shell,
                    Some(AppIdentity::new("kitty")),
                ))
                .verdict,
            Verdict::Deny
        );
        let saved = toml::to_string(&app).unwrap();
        assert!(saved.contains("[review]"), "{saved}");
        assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), app);
    }

    #[test]
    fn invalid_review_section_fails_the_load() {
        // Unknown action name: validated by ReviewPolicy::from_config.
        let bad_action = "version = 1\n[routing]\n[review.actions]\nclik = \"auto\"\n";
        assert!(AppConfig::from_toml_str(bad_action).is_err());
        // Unknown field inside [review]: deny_unknown_fields.
        let bad_field = "version = 1\n[routing]\n[review]\nclik = \"auto\"\n";
        assert!(AppConfig::from_toml_str(bad_field).is_err());
        // Empty app pattern.
        let bad_pattern = "version = 1\n[routing]\n[review]\ndenied_apps = [\"  \"]\n";
        assert!(AppConfig::from_toml_str(bad_pattern).is_err());
        // [review] marks the file as v1 even when [routing] carries
        // no v1-only key and no other v1 section is present.
        let marked = AppConfig::from_toml_str(
            "[routing]\nspeech = \"disabled\"\n[review]\ndefault = \"deny\"\n",
        )
        .unwrap();
        assert!(marked.review.is_some());
    }
}
