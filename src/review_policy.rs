//! ReviewPolicy: configurable gate for DeskDive actions.
//!
//! Inspired by the upstream ReviewPolicy / denied_apps / excluded_apps
//! work (squashes 0bf4317 / 53e5c75), reimplemented and adapted for
//! DeskDive's HUD review gate. Credit: upstream DeskDive contributors.
//!
//! Precedence (first match wins, `denied` beats everything):
//!   1. `denied_apps`    -> Deny   (hard block, no override)
//!   2. `excluded_apps`  -> Deny   (also skip capture/context, see
//!      [`ReviewPolicy::is_excluded`])
//!   3. `app_actions[app][action]`
//!   4. `apps[app]`
//!   5. `actions[action]`
//!   6. built-in per-action default
//!   7. `default`
//!
//! Safety floors applied after resolution (never weaken a Deny):
//!   - destructive actions (shell / file_delete / close_app) resolved
//!     to Auto are raised to Confirm unless `allow_auto_destructive`;
//!   - unknown action kinds are at least Confirm;
//!   - a mutating action with no app identity, while a denied/excluded
//!     list is non-empty, is at least Confirm (cannot prove it is not
//!     a denied app).
//!
//! Audit: [`ReviewPolicy::audit_line`] emits only action kind, verdict,
//! reason code and a short hash of the app identity. `ActionRequest`
//! deliberately carries no payload (no typed text, no window title,
//! no coordinates), so the audit log cannot leak them.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// What the policy says about an action, as written in `deskdive.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Execute without asking.
    #[serde(alias = "allow")]
    Auto,
    /// Ask in the HUD review gate first.
    #[serde(alias = "ask")]
    Confirm,
    /// Never execute.
    #[serde(alias = "block")]
    Deny,
}

impl Mode {
    fn is_confirm(&self) -> bool {
        *self == Mode::Confirm
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Confirm => "confirm",
            Mode::Deny => "deny",
        }
    }
}

/// Kind of action being gated. Extend by adding a variant + `as_str`
/// arm; unknown strings from config are a load-time error, unknown
/// kinds at runtime floor to Confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActionKind {
    Click,
    DoubleClick,
    Drag,
    Scroll,
    TypeText,
    KeyPress,
    LaunchApp,
    CloseApp,
    Shell,
    FileWrite,
    FileDelete,
    Screenshot,
    ReadContext,
    Unknown,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActionKind::Click => "click",
            ActionKind::DoubleClick => "double_click",
            ActionKind::Drag => "drag",
            ActionKind::Scroll => "scroll",
            ActionKind::TypeText => "type_text",
            ActionKind::KeyPress => "key_press",
            ActionKind::LaunchApp => "launch_app",
            ActionKind::CloseApp => "close_app",
            ActionKind::Shell => "shell",
            ActionKind::FileWrite => "file_write",
            ActionKind::FileDelete => "file_delete",
            ActionKind::Screenshot => "screenshot",
            ActionKind::ReadContext => "read_context",
            ActionKind::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "click" => ActionKind::Click,
            "double_click" => ActionKind::DoubleClick,
            "drag" => ActionKind::Drag,
            "scroll" => ActionKind::Scroll,
            "type_text" | "type" => ActionKind::TypeText,
            "key_press" | "key" => ActionKind::KeyPress,
            "launch_app" | "launch" => ActionKind::LaunchApp,
            "close_app" | "close" => ActionKind::CloseApp,
            "shell" => ActionKind::Shell,
            "file_write" => ActionKind::FileWrite,
            "file_delete" | "delete" => ActionKind::FileDelete,
            "screenshot" => ActionKind::Screenshot,
            "read_context" | "read" => ActionKind::ReadContext,
            _ => return None,
        })
    }

    /// Built-in default when neither config nor `default` decides.
    /// Safe by construction: only `scroll` is Auto; everything that
    /// mutates state or observes the screen confirms first. This
    /// preserves today's behaviour (click goes through HUD review).
    fn builtin_default(self) -> Mode {
        match self {
            ActionKind::Scroll => Mode::Auto,
            _ => Mode::Confirm,
        }
    }

    fn is_destructive(self) -> bool {
        matches!(
            self,
            ActionKind::Shell | ActionKind::FileDelete | ActionKind::CloseApp
        )
    }

    fn is_mutating(self) -> bool {
        !matches!(
            self,
            ActionKind::Scroll | ActionKind::Screenshot | ActionKind::ReadContext
        )
    }
}

/// Identity of the target app. Match on identifiers only
/// (app_id / wm_class / executable basename), never on window title,
/// which any app can spoof.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppIdentity {
    pub app_id: Option<String>,
    pub wm_class: Option<String>,
    pub exe: Option<String>,
}

impl AppIdentity {
    pub fn new(app_id: impl Into<String>) -> Self {
        Self {
            app_id: Some(app_id.into()),
            ..Self::default()
        }
    }

    pub fn with_wm_class(mut self, wm_class: impl Into<String>) -> Self {
        self.wm_class = Some(wm_class.into());
        self
    }

    pub fn with_exe(mut self, exe: impl Into<String>) -> Self {
        self.exe = Some(exe.into());
        self
    }

    fn identifiers(&self) -> Vec<String> {
        let mut out = Vec::new();
        for v in [&self.app_id, &self.wm_class, &self.exe]
            .into_iter()
            .flatten()
        {
            // exe may arrive as a full path; match on basename.
            let base = v.rsplit('/').next().unwrap_or(v);
            let n = normalize(base);
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.identifiers().is_empty()
    }
}

/// One gated action. No payload fields by design (see module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRequest {
    pub kind: ActionKind,
    pub app: Option<AppIdentity>,
}

impl ActionRequest {
    pub fn new(kind: ActionKind, app: Option<AppIdentity>) -> Self {
        Self { kind, app }
    }

    /// Convenience constructor for the autonomous-click path (frente 7).
    pub fn click(app: AppIdentity) -> Self {
        Self::new(ActionKind::Click, Some(app))
    }
}

/// Final gate verdict for the caller to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Execute now.
    Allow,
    /// Show the HUD review gate; execute only on approval.
    Confirm,
    /// Do not execute; surface `reason` to the user/log.
    Deny,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Allow => "allow",
            Verdict::Confirm => "confirm",
            Verdict::Deny => "deny",
        }
    }
}

/// Why the policy decided what it decided. Stable codes for audit logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    DeniedApp,
    ExcludedApp,
    AppActionRule,
    AppRule,
    ActionRule,
    BuiltinDefault,
    GlobalDefault,
    DestructiveFloor,
    UnknownActionFloor,
    UnknownAppFloor,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::DeniedApp => "denied_app",
            Reason::ExcludedApp => "excluded_app",
            Reason::AppActionRule => "app_action_rule",
            Reason::AppRule => "app_rule",
            Reason::ActionRule => "action_rule",
            Reason::BuiltinDefault => "builtin_default",
            Reason::GlobalDefault => "global_default",
            Reason::DestructiveFloor => "destructive_floor",
            Reason::UnknownActionFloor => "unknown_action_floor",
            Reason::UnknownAppFloor => "unknown_app_floor",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub verdict: Verdict,
    pub reason: Reason,
    pub kind: ActionKind,
}

impl Decision {
    pub fn is_allowed(self) -> bool {
        self.verdict == Verdict::Allow
    }
    pub fn needs_review(self) -> bool {
        self.verdict == Verdict::Confirm
    }
    pub fn is_denied(self) -> bool {
        self.verdict == Verdict::Deny
    }
}

/// `[review]` section of `deskdive.toml`. All fields optional. In
/// `AppConfig` the whole section is an `Option`: absent means the
/// policy is not consulted at all and the existing gate decides
/// exactly as before; present (even empty) opts into these defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewPolicyConfig {
    /// Fallback for actions with no rule. Default: confirm.
    #[serde(rename = "default", skip_serializing_if = "Mode::is_confirm")]
    pub default_mode: Mode,
    /// Per-action rules: `[review.actions] click = "auto"`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub actions: BTreeMap<String, Mode>,
    /// Per-app rules: `[review.apps] firefox = "auto"`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub apps: BTreeMap<String, Mode>,
    /// Per-app-per-action: `[review.app_actions.firefox] click = "deny"`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub app_actions: BTreeMap<String, BTreeMap<String, Mode>>,
    /// Hard block: no action may target these apps. Beats everything.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub denied_apps: Vec<String>,
    /// Privacy exclusion: no action, and callers must also skip
    /// screenshot/context capture for these apps.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_apps: Vec<String>,
    /// Opt-in escape hatch for the destructive-action floor.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_auto_destructive: bool,
}

impl Default for ReviewPolicyConfig {
    fn default() -> Self {
        Self {
            default_mode: Mode::Confirm,
            actions: BTreeMap::new(),
            apps: BTreeMap::new(),
            app_actions: BTreeMap::new(),
            denied_apps: Vec::new(),
            excluded_apps: Vec::new(),
            allow_auto_destructive: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    UnknownAction(String),
    EmptyAppPattern,
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PolicyError::UnknownAction(a) => {
                write!(f, "review policy: unknown action {a:?} in config")
            }
            PolicyError::EmptyAppPattern => {
                write!(f, "review policy: empty app pattern in config")
            }
        }
    }
}

impl std::error::Error for PolicyError {}

fn normalize(s: &str) -> String {
    let t = s.trim().to_ascii_lowercase();
    t.strip_suffix(".desktop").unwrap_or(&t).to_string()
}

/// Pattern match: exact after normalization, or `*` at either/both
/// ends for prefix/suffix/contains. No other globbing, on purpose:
/// a pattern the user cannot predict is a policy hole.
fn pattern_matches(pattern: &str, ident: &str) -> bool {
    let p = normalize(pattern);
    match (p.starts_with('*'), p.ends_with('*'), p.len()) {
        (true, true, len) if len >= 2 => ident.contains(&p[1..len - 1]),
        (true, false, _) => ident.ends_with(&p[1..]),
        (false, true, len) if len >= 1 => ident.starts_with(&p[..len - 1]),
        _ => p == ident,
    }
}

fn any_match(patterns: &[String], idents: &[String]) -> bool {
    patterns
        .iter()
        .any(|p| idents.iter().any(|i| pattern_matches(p, i)))
}

/// Validated, normalized policy ready to evaluate requests.
#[derive(Debug, Clone)]
pub struct ReviewPolicy {
    default_mode: Mode,
    actions: BTreeMap<ActionKind, Mode>,
    apps: Vec<(String, Mode)>,
    app_actions: Vec<(String, BTreeMap<ActionKind, Mode>)>,
    denied_apps: Vec<String>,
    excluded_apps: Vec<String>,
    allow_auto_destructive: bool,
}

impl Default for ReviewPolicy {
    fn default() -> Self {
        // Infallible: the default config is valid by construction.
        Self::from_config(ReviewPolicyConfig::default())
            .expect("default review policy config is valid")
    }
}

impl ReviewPolicy {
    pub fn from_config(cfg: ReviewPolicyConfig) -> Result<Self, PolicyError> {
        let parse_actions = |m: &BTreeMap<String, Mode>| {
            let mut out = BTreeMap::new();
            for (name, mode) in m {
                let kind = ActionKind::parse(name)
                    .ok_or_else(|| PolicyError::UnknownAction(name.clone()))?;
                out.insert(kind, *mode);
            }
            Ok::<_, PolicyError>(out)
        };
        let check_patterns = |v: &[String]| {
            if v.iter().any(|p| normalize(p).is_empty()) {
                return Err(PolicyError::EmptyAppPattern);
            }
            Ok::<_, PolicyError>(())
        };

        check_patterns(&cfg.denied_apps)?;
        check_patterns(&cfg.excluded_apps)?;
        let mut apps = Vec::new();
        for (app, mode) in &cfg.apps {
            if normalize(app).is_empty() {
                return Err(PolicyError::EmptyAppPattern);
            }
            apps.push((app.clone(), *mode));
        }
        let mut app_actions = Vec::new();
        for (app, m) in &cfg.app_actions {
            if normalize(app).is_empty() {
                return Err(PolicyError::EmptyAppPattern);
            }
            app_actions.push((app.clone(), parse_actions(m)?));
        }

        Ok(Self {
            default_mode: cfg.default_mode,
            actions: parse_actions(&cfg.actions)?,
            apps,
            app_actions,
            denied_apps: cfg.denied_apps,
            excluded_apps: cfg.excluded_apps,
            allow_auto_destructive: cfg.allow_auto_destructive,
        })
    }

    /// True when capture/context must skip this app entirely.
    pub fn is_excluded(&self, app: &AppIdentity) -> bool {
        any_match(&self.excluded_apps, &app.identifiers())
    }

    pub fn is_denied(&self, app: &AppIdentity) -> bool {
        any_match(&self.denied_apps, &app.identifiers())
    }

    /// True when any rule can only be decided with the target app's
    /// identity (hard lists or per-app rules). Callers use this to
    /// decide whether resolving the identity is worth a capture.
    pub fn needs_app_identity(&self) -> bool {
        !self.denied_apps.is_empty()
            || !self.excluded_apps.is_empty()
            || !self.apps.is_empty()
            || !self.app_actions.is_empty()
    }

    pub fn has_excluded_apps(&self) -> bool {
        !self.excluded_apps.is_empty()
    }

    pub fn evaluate(&self, req: &ActionRequest) -> Decision {
        let idents = req
            .app
            .as_ref()
            .map(|a| a.identifiers())
            .unwrap_or_default();
        let decide = |verdict, reason| Decision {
            verdict,
            reason,
            kind: req.kind,
        };

        // 1-2. Hard lists beat every rule, including per-app auto.
        if any_match(&self.denied_apps, &idents) {
            return decide(Verdict::Deny, Reason::DeniedApp);
        }
        if any_match(&self.excluded_apps, &idents) {
            return decide(Verdict::Deny, Reason::ExcludedApp);
        }

        // 3-7. Most specific rule wins.
        let (mode, reason) = if let Some(m) = self
            .app_actions
            .iter()
            .find(|(app, _)| idents.iter().any(|i| pattern_matches(app, i)))
            .and_then(|(_, m)| m.get(&req.kind))
        {
            (*m, Reason::AppActionRule)
        } else if let Some(m) = self
            .apps
            .iter()
            .find(|(app, _)| idents.iter().any(|i| pattern_matches(app, i)))
            .map(|(_, m)| m)
        {
            (*m, Reason::AppRule)
        } else if let Some(m) = self.actions.get(&req.kind) {
            (*m, Reason::ActionRule)
        } else if self.default_mode != Mode::Confirm {
            // An explicit non-confirm global default is a deliberate
            // user choice; it outranks the built-in per-action table.
            (self.default_mode, Reason::GlobalDefault)
        } else {
            (req.kind.builtin_default(), Reason::BuiltinDefault)
        };

        let mut verdict = match mode {
            Mode::Auto => Verdict::Allow,
            Mode::Confirm => Verdict::Confirm,
            Mode::Deny => Verdict::Deny,
        };
        let mut reason = reason;

        // Safety floors: raise Auto to Confirm, never touch Deny.
        if verdict == Verdict::Allow {
            let floor = if req.kind == ActionKind::Unknown {
                Some(Reason::UnknownActionFloor)
            } else if req.kind.is_destructive() && !self.allow_auto_destructive {
                Some(Reason::DestructiveFloor)
            } else if req.kind.is_mutating()
                && idents.is_empty()
                && (!self.denied_apps.is_empty() || !self.excluded_apps.is_empty())
            {
                Some(Reason::UnknownAppFloor)
            } else {
                None
            };
            if let Some(f) = floor {
                verdict = Verdict::Confirm;
                reason = f;
            }
        }

        decide(verdict, reason)
    }

    /// Evaluate and return a redacted audit line for the log.
    /// Contains no app name, title, typed text or coordinates.
    pub fn evaluate_audited(&self, req: &ActionRequest) -> (Decision, String) {
        let d = self.evaluate(req);
        (d, self.audit_line(req, &d))
    }

    pub fn audit_line(&self, req: &ActionRequest, d: &Decision) -> String {
        let app_hash = req
            .app
            .as_ref()
            .filter(|a| !a.is_empty())
            .map(|a| format!("{:08x}", fnv1a(&a.identifiers().join("|"))))
            .unwrap_or_else(|| "none".to_string());
        format!(
            "review_policy action={} verdict={} reason={} app={}",
            req.kind.as_str(),
            d.verdict.as_str(),
            d.reason.as_str(),
            app_hash
        )
    }
}

/// FNV-1a 32-bit: stable, dependency-free, good enough to correlate
/// audit lines for the same app without printing its name.
fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(toml_like: ReviewPolicyConfig) -> ReviewPolicy {
        ReviewPolicy::from_config(toml_like).unwrap()
    }

    fn cfg() -> ReviewPolicyConfig {
        ReviewPolicyConfig::default()
    }

    fn app(id: &str) -> Option<AppIdentity> {
        Some(AppIdentity::new(id))
    }

    #[test]
    fn defaults_preserve_hud_review_for_click() {
        let p = ReviewPolicy::default();
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("firefox")));
        assert_eq!(d.verdict, Verdict::Confirm);
        assert_eq!(d.reason, Reason::BuiltinDefault);
    }

    #[test]
    fn default_matrix() {
        let p = ReviewPolicy::default();
        let cases = [
            (ActionKind::Click, Verdict::Confirm),
            (ActionKind::TypeText, Verdict::Confirm),
            (ActionKind::KeyPress, Verdict::Confirm),
            (ActionKind::Drag, Verdict::Confirm),
            (ActionKind::LaunchApp, Verdict::Confirm),
            (ActionKind::Shell, Verdict::Confirm),
            (ActionKind::FileWrite, Verdict::Confirm),
            (ActionKind::FileDelete, Verdict::Confirm),
            (ActionKind::Screenshot, Verdict::Confirm),
            (ActionKind::Scroll, Verdict::Allow),
            (ActionKind::Unknown, Verdict::Confirm),
        ];
        for (kind, want) in cases {
            let d = p.evaluate(&ActionRequest::new(kind, app("firefox")));
            assert_eq!(d.verdict, want, "kind={}", kind.as_str());
        }
    }

    #[test]
    fn denied_beats_app_auto_and_action_auto_and_global_auto() {
        let mut c = cfg();
        c.default_mode = Mode::Auto;
        c.actions.insert("click".into(), Mode::Auto);
        c.apps.insert("keepassxc".into(), Mode::Auto);
        c.app_actions.insert(
            "keepassxc".into(),
            BTreeMap::from([("click".to_string(), Mode::Auto)]),
        );
        c.denied_apps = vec!["keepassxc".into()];
        let p = policy(c);
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("KeePassXC")));
        assert_eq!((d.verdict, d.reason), (Verdict::Deny, Reason::DeniedApp));
    }

    #[test]
    fn excluded_denies_and_flags_capture_skip() {
        let mut c = cfg();
        c.apps.insert("signal".into(), Mode::Auto);
        c.excluded_apps = vec!["signal".into()];
        let p = policy(c);
        let id = AppIdentity::new("signal");
        assert!(p.is_excluded(&id));
        assert!(!p.is_denied(&id));
        let d = p.evaluate(&ActionRequest::new(ActionKind::Screenshot, Some(id)));
        assert_eq!((d.verdict, d.reason), (Verdict::Deny, Reason::ExcludedApp));
    }

    #[test]
    fn denied_beats_excluded_reason() {
        let mut c = cfg();
        c.denied_apps = vec!["bank".into()];
        c.excluded_apps = vec!["bank".into()];
        let p = policy(c);
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("bank")));
        assert_eq!(d.reason, Reason::DeniedApp);
    }

    #[test]
    fn precedence_app_action_over_app_over_action_over_default() {
        let mut c = cfg();
        c.default_mode = Mode::Deny;
        c.actions.insert("click".into(), Mode::Confirm);
        c.apps.insert("firefox".into(), Mode::Auto);
        c.app_actions.insert(
            "firefox".into(),
            BTreeMap::from([("click".to_string(), Mode::Deny)]),
        );
        let p = policy(c);
        // app+action wins
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("firefox")));
        assert_eq!(
            (d.verdict, d.reason),
            (Verdict::Deny, Reason::AppActionRule)
        );
        // app rule for other actions
        let d = p.evaluate(&ActionRequest::new(ActionKind::Scroll, app("firefox")));
        assert_eq!((d.verdict, d.reason), (Verdict::Allow, Reason::AppRule));
        // action rule for other apps
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("code")));
        assert_eq!(
            (d.verdict, d.reason),
            (Verdict::Confirm, Reason::ActionRule)
        );
        // global default for the rest
        let d = p.evaluate(&ActionRequest::new(ActionKind::Drag, app("code")));
        assert_eq!(
            (d.verdict, d.reason),
            (Verdict::Deny, Reason::GlobalDefault)
        );
    }

    #[test]
    fn explicit_global_auto_outranks_builtin_but_not_floors() {
        let mut c = cfg();
        c.default_mode = Mode::Auto;
        let p = policy(c);
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("firefox")));
        assert_eq!(
            (d.verdict, d.reason),
            (Verdict::Allow, Reason::GlobalDefault)
        );
        // destructive floor still applies
        let d = p.evaluate(&ActionRequest::new(ActionKind::Shell, app("firefox")));
        assert_eq!(
            (d.verdict, d.reason),
            (Verdict::Confirm, Reason::DestructiveFloor)
        );
    }

    #[test]
    fn destructive_auto_requires_explicit_opt_in() {
        let mut c = cfg();
        c.actions.insert("shell".into(), Mode::Auto);
        let p = policy(c.clone());
        let d = p.evaluate(&ActionRequest::new(ActionKind::Shell, app("kitty")));
        assert_eq!(d.verdict, Verdict::Confirm);
        assert_eq!(d.reason, Reason::DestructiveFloor);

        c.allow_auto_destructive = true;
        let p = policy(c);
        let d = p.evaluate(&ActionRequest::new(ActionKind::Shell, app("kitty")));
        assert_eq!(d.verdict, Verdict::Allow);
    }

    #[test]
    fn unknown_app_with_denied_list_floors_mutating_auto() {
        let mut c = cfg();
        c.actions.insert("click".into(), Mode::Auto);
        c.denied_apps = vec!["keepassxc".into()];
        let p = policy(c);
        let d = p.evaluate(&ActionRequest::new(ActionKind::Click, None));
        assert_eq!(
            (d.verdict, d.reason),
            (Verdict::Confirm, Reason::UnknownAppFloor)
        );
        // known, non-denied app still auto
        let d = p.evaluate(&ActionRequest::click(AppIdentity::new("firefox")));
        assert_eq!(d.verdict, Verdict::Allow);
        // non-mutating unknown app is not floored
        let d = p.evaluate(&ActionRequest::new(ActionKind::Scroll, None));
        assert_eq!(d.verdict, Verdict::Allow);
    }

    #[test]
    fn matching_normalizes_case_desktop_suffix_and_exe_path() {
        let mut c = cfg();
        c.denied_apps = vec!["org.keepassxc.KeePassXC.desktop".into()];
        let p = policy(c);
        let id = AppIdentity::new("org.keepassxc.keepassxc");
        assert!(p.is_denied(&id));
        let id = AppIdentity::default().with_exe("/usr/bin/keepassxc");
        let mut c = cfg();
        c.denied_apps = vec!["keepassxc".into()];
        assert!(policy(c).is_denied(&id));
        // wm_class also matches
        let id = AppIdentity::new("unknown-id").with_wm_class("KeePassXC");
        let mut c = cfg();
        c.denied_apps = vec!["keepassxc".into()];
        assert!(policy(c).is_denied(&id));
    }

    #[test]
    fn wildcard_patterns_prefix_suffix_contains_only() {
        let mut c = cfg();
        c.denied_apps = vec!["*bank*".into(), "org.gnome.*".into(), "*.vault".into()];
        let p = policy(c);
        assert!(p.is_denied(&AppIdentity::new("mybankapp")));
        assert!(p.is_denied(&AppIdentity::new("org.gnome.secrets")));
        assert!(p.is_denied(&AppIdentity::new("pass.vault")));
        assert!(!p.is_denied(&AppIdentity::new("firefox")));
        // interior star is literal, not a glob
        let mut c = cfg();
        c.denied_apps = vec!["fi*efox".into()];
        assert!(!policy(c).is_denied(&AppIdentity::new("firefox")));
    }

    #[test]
    fn config_validation_rejects_unknown_action_and_empty_pattern() {
        let mut c = cfg();
        c.actions.insert("clik".into(), Mode::Auto);
        assert!(matches!(
            ReviewPolicy::from_config(c),
            Err(PolicyError::UnknownAction(_))
        ));
        let mut c = cfg();
        c.denied_apps = vec!["  ".into()];
        assert!(matches!(
            ReviewPolicy::from_config(c),
            Err(PolicyError::EmptyAppPattern)
        ));
    }

    #[test]
    fn audit_line_is_redacted_and_stable() {
        let mut c = cfg();
        c.denied_apps = vec!["keepassxc".into()];
        let p = policy(c);
        let req = ActionRequest::click(AppIdentity::new("keepassxc"));
        let (d, line) = p.evaluate_audited(&req);
        assert_eq!(d.verdict, Verdict::Deny);
        assert!(!line.contains("keepassxc"), "audit leaked app name: {line}");
        assert!(line.contains("action=click"));
        assert!(line.contains("verdict=deny"));
        assert!(line.contains("reason=denied_app"));
        // same app -> same hash, different app -> different hash
        let (_, line2) = p.evaluate_audited(&req);
        assert_eq!(line, line2);
        let (_, line3) = p.evaluate_audited(&ActionRequest::click(AppIdentity::new("firefox")));
        assert_ne!(line, line3);
        // no app -> app=none
        let (_, line4) = p.evaluate_audited(&ActionRequest::new(ActionKind::Click, None));
        assert!(line4.contains("app=none"));
    }

    #[test]
    fn deny_mode_rules_are_not_weakened_by_floors() {
        let mut c = cfg();
        c.actions.insert("shell".into(), Mode::Deny);
        c.allow_auto_destructive = true;
        let p = policy(c);
        let d = p.evaluate(&ActionRequest::new(ActionKind::Shell, app("kitty")));
        assert_eq!(d.verdict, Verdict::Deny);
    }

    #[test]
    fn config_deserializes_from_toml_shape() {
        // Same shape as deskdive.toml [review]; exercised via JSON so
        // this module stays free of a toml dependency of its own.
        let json = r#"{
            "default": "confirm",
            "actions": {"click": "auto", "shell": "deny"},
            "apps": {"firefox": "auto"},
            "app_actions": {"firefox": {"type_text": "confirm"}},
            "denied_apps": ["keepassxc"],
            "excluded_apps": ["signal"],
            "allow_auto_destructive": false
        }"#;
        let cfg: ReviewPolicyConfig = serde_json::from_str(json).unwrap();
        let p = ReviewPolicy::from_config(cfg).unwrap();
        assert_eq!(
            p.evaluate(&ActionRequest::click(AppIdentity::new("firefox")))
                .verdict,
            Verdict::Allow
        );
        assert_eq!(
            p.evaluate(&ActionRequest::click(AppIdentity::new("keepassxc")))
                .verdict,
            Verdict::Deny
        );
        // unknown fields are rejected, not silently ignored
        assert!(serde_json::from_str::<ReviewPolicyConfig>(r#"{"clik": "auto"}"#).is_err());
        // aliases
        let cfg: ReviewPolicyConfig = serde_json::from_str(r#"{"default": "ask"}"#).unwrap();
        assert_eq!(cfg.default_mode, Mode::Confirm);
    }

    #[test]
    fn config_serializes_only_non_defaults_and_roundtrips() {
        // A present-but-empty [review] must not grow fields on save.
        let empty = serde_json::to_string(&ReviewPolicyConfig::default()).unwrap();
        assert_eq!(empty, "{}");
        let mut c = cfg();
        c.denied_apps = vec!["keepassxc".into()];
        c.actions.insert("click".into(), Mode::Auto);
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("excluded_apps"), "{text}");
        assert_eq!(
            serde_json::from_str::<ReviewPolicyConfig>(&text).unwrap(),
            c
        );
        // Identity is only needed when an app-scoped rule exists.
        assert!(!policy(cfg()).needs_app_identity());
        assert!(policy(c).needs_app_identity());
        assert!(!policy(cfg()).has_excluded_apps());
    }
}
