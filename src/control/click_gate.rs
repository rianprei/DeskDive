//! Frente 7 — gate de click autônomo do DeskDive (módulo standalone, Rust puro, sem deps).
//! Ponto de integração: chamar `ClickGate::decide` DEPOIS do decider de visão e
//! DEPOIS da ReviewPolicy da frente 2 (se existir). Este gate só RESTRINGE:
//! decisão final = a mais restritiva entre ReviewPolicy e este gate.
//! Default seguro: mode = Confirm (nada clica sozinho sem opt-in explícito).

use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClickMode {
    /// Default. Todo click pede Confirm no HUD (comportamento atual).
    Confirm,
    /// Autônomo só em apps da allowlist (e fora da denylist).
    Allowlist,
    /// Autônomo em qualquer app fora da denylist/excluded.
    AllExceptDenied,
}

#[derive(Clone, Debug)]
pub struct ClickConfig {
    pub mode: ClickMode,
    /// Kill-switch por config; além dele: env DESKDIVE_CLICK_KILL=1 e arquivo
    /// ~/.config/deskdive/CLICK_DISABLED (checados a cada click pelo chamador,
    /// que passa `kill_switch_active`). Qualquer um ligado => volta pra Confirm.
    pub kill_switch: bool,
    /// Nunca clicar (nem com Confirm do agente): gerenciadores de senha etc.
    pub denied_apps: Vec<String>,
    /// Nunca autônomo; sempre Confirm. (alias do excluded_apps da frente 2)
    pub excluded_apps: Vec<String>,
    pub allowed_apps: Vec<String>,
    pub max_clicks_per_minute: u32,
    pub min_interval_ms: u64,
}

impl Default for ClickConfig {
    fn default() -> Self {
        Self {
            mode: ClickMode::Confirm,
            kill_switch: false,
            denied_apps: builtin_denied().iter().map(|s| s.to_string()).collect(),
            excluded_apps: Vec::new(),
            allowed_apps: Vec::new(),
            max_clicks_per_minute: 10,
            min_interval_ms: 800,
        }
    }
}

pub fn builtin_denied() -> &'static [&'static str] {
    &[
        "keepassxc",
        "bitwarden",
        "1password",
        "gnome-keyring",
        "kwallet",
        "seahorse",
        "authenticator",
    ]
}

/// Rótulos destrutivos/irreversíveis (PT+EN): sempre Confirm, em qualquer mode.
const DESTRUCTIVE: &[&str] = &[
    "delete",
    "excluir",
    "apagar",
    "remover",
    "remove",
    "discard",
    "descartar",
    "send",
    "enviar",
    "buy",
    "comprar",
    "pay",
    "pagar",
    "checkout",
    "install",
    "instalar",
    "format",
    "formatar",
    "shutdown",
    "desligar",
    "restart",
    "reiniciar",
    "overwrite",
    "substituir",
    "unsubscribe",
    "cancelar assinatura",
    "transferir",
    "pix",
    "confirmar pagamento",
];

/// Rótulos ambíguos: sempre Confirm (o alvo real não dá pra inferir do rótulo).
const AMBIGUOUS: &[&str] = &[
    "ok",
    "sim",
    "yes",
    "continuar",
    "continue",
    "próximo",
    "proximo",
    "next",
    "aceitar",
    "accept",
    "permitir",
    "allow",
    "confirmar",
    "confirm",
    "apply",
    "aplicar",
];

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Decision {
    AllowAutonomous,
    RequireConfirm(&'static str),
    Deny(&'static str),
}

pub struct ClickRequest<'a> {
    /// wm_class / app_id da janela alvo (lowercase comparado).
    pub app: &'a str,
    /// Rótulo do elemento que a visão identificou (pode ser vazio).
    pub label: &'a str,
    pub x: i32,
    pub y: i32,
    /// Título ambíguo já pula no decider (#204); se chegar aqui, confirma.
    pub title_ambiguous: bool,
    pub kill_switch_active: bool,
}

pub struct ClickGate {
    cfg: ClickConfig,
    /// Timestamps (ms monotônicos injetados) dos clicks autônomos executados.
    history: VecDeque<u64>,
}

impl ClickGate {
    pub fn new(cfg: ClickConfig) -> Self {
        Self {
            cfg,
            history: VecDeque::new(),
        }
    }

    fn app_matches(list: &[String], app: &str) -> bool {
        let app = app.to_ascii_lowercase();
        list.iter().any(|e| app.contains(&e.to_ascii_lowercase()))
    }

    pub fn decide(&mut self, req: &ClickRequest, now_ms: u64) -> Decision {
        // 1. Denied: nem autônomo nem via Confirm do agente.
        if Self::app_matches(&self.cfg.denied_apps, req.app) {
            return Decision::Deny("denied_app");
        }
        // 2. Kill-switch / mode default: comportamento atual (Confirm no HUD).
        if self.cfg.kill_switch || req.kill_switch_active {
            return Decision::RequireConfirm("kill_switch");
        }
        if self.cfg.mode == ClickMode::Confirm {
            return Decision::RequireConfirm("mode_confirm");
        }
        // 3. Excluded (frente 2): nunca autônomo.
        if Self::app_matches(&self.cfg.excluded_apps, req.app) {
            return Decision::RequireConfirm("excluded_app");
        }
        // 4. Allowlist mode exige app listado; lista vazia = nada autônomo.
        if self.cfg.mode == ClickMode::Allowlist
            && !Self::app_matches(&self.cfg.allowed_apps, req.app)
        {
            return Decision::RequireConfirm("not_in_allowlist");
        }
        // 5. Título ambíguo (#204) e rótulo vazio/destrutivo/ambíguo: Confirm.
        if req.title_ambiguous {
            return Decision::RequireConfirm("ambiguous_title");
        }
        let label = req.label.trim().to_ascii_lowercase();
        if label.is_empty() {
            return Decision::RequireConfirm("empty_label");
        }
        if DESTRUCTIVE.iter().any(|k| label.contains(k)) {
            return Decision::RequireConfirm("destructive_label");
        }
        if AMBIGUOUS.iter().any(|k| label == *k) {
            return Decision::RequireConfirm("ambiguous_label");
        }
        // 6. Rate-limit: intervalo mínimo + teto por minuto (janela deslizante).
        while let Some(&t) = self.history.front() {
            if now_ms.saturating_sub(t) >= 60_000 {
                self.history.pop_front();
            } else {
                break;
            }
        }
        if let Some(&last) = self.history.back()
            && now_ms.saturating_sub(last) < self.cfg.min_interval_ms
        {
            return Decision::RequireConfirm("rate_limit_interval");
        }
        if self.history.len() as u32 >= self.cfg.max_clicks_per_minute {
            return Decision::RequireConfirm("rate_limit_per_minute");
        }
        self.history.push_back(now_ms);
        Decision::AllowAutonomous
    }
}

/// Linha de audit JSONL redigida: sem título de janela, sem texto da tela;
/// rótulo truncado e com sequências longas de dígitos/tokens mascaradas.
pub fn audit_line(ts_unix: u64, req: &ClickRequest, decision: &Decision) -> String {
    let (kind, reason) = match decision {
        Decision::AllowAutonomous => ("allow", ""),
        Decision::RequireConfirm(r) => ("confirm", *r),
        Decision::Deny(r) => ("deny", *r),
    };
    format!(
        "{{\"ts\":{},\"app\":\"{}\",\"label\":\"{}\",\"x\":{},\"y\":{},\"decision\":\"{}\",\"reason\":\"{}\"}}",
        ts_unix,
        json_escape(&req.app.to_ascii_lowercase()),
        json_escape(&redact(req.label)),
        req.x,
        req.y,
        kind,
        reason,
    )
}

fn redact(s: &str) -> String {
    let mut out = String::new();
    let mut run = 0usize;
    for ch in s.chars().take(48) {
        if ch.is_ascii_digit() {
            run += 1;
            if run > 3 {
                continue;
            }
            out.push('#');
        } else {
            run = 0;
            out.push(ch);
        }
    }
    out
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req<'a>(app: &'a str, label: &'a str) -> ClickRequest<'a> {
        ClickRequest {
            app,
            label,
            x: 10,
            y: 20,
            title_ambiguous: false,
            kill_switch_active: false,
        }
    }
    fn gate(mode: ClickMode) -> ClickGate {
        let cfg = ClickConfig {
            mode,
            allowed_apps: vec!["deskdive-test".into()],
            excluded_apps: vec!["bank".into()],
            ..ClickConfig::default()
        };
        ClickGate::new(cfg)
    }

    #[test]
    fn default_confirm_never_autonomous() {
        let mut g = ClickGate::new(ClickConfig::default());
        assert_eq!(
            g.decide(&req("firefox", "Abrir arquivo"), 0),
            Decision::RequireConfirm("mode_confirm")
        );
    }
    #[test]
    fn allowlist_allows_listed_benign() {
        let mut g = gate(ClickMode::Allowlist);
        assert_eq!(
            g.decide(&req("deskdive-test", "Marcador GIRASSOL"), 0),
            Decision::AllowAutonomous
        );
    }
    #[test]
    fn allowlist_blocks_unlisted() {
        let mut g = gate(ClickMode::Allowlist);
        assert_eq!(
            g.decide(&req("firefox", "Abrir"), 0),
            Decision::RequireConfirm("not_in_allowlist")
        );
    }
    #[test]
    fn denied_app_denied_even_in_all_mode() {
        let mut g = gate(ClickMode::AllExceptDenied);
        assert_eq!(
            g.decide(&req("keepassxc", "Desbloquear"), 0),
            Decision::Deny("denied_app")
        );
    }
    #[test]
    fn excluded_and_destructive_and_ambiguous_confirm() {
        let mut g = gate(ClickMode::AllExceptDenied);
        assert_eq!(
            g.decide(&req("mybank", "Extrato"), 0),
            Decision::RequireConfirm("excluded_app")
        );
        assert_eq!(
            g.decide(&req("files", "Excluir arquivo"), 1_000),
            Decision::RequireConfirm("destructive_label")
        );
        assert_eq!(
            g.decide(&req("files", "OK"), 2_000),
            Decision::RequireConfirm("ambiguous_label")
        );
        assert_eq!(
            g.decide(&req("files", ""), 3_000),
            Decision::RequireConfirm("empty_label")
        );
    }
    #[test]
    fn kill_switch_forces_confirm() {
        let mut g = gate(ClickMode::AllExceptDenied);
        let mut r = req("files", "Abrir pasta");
        r.kill_switch_active = true;
        assert_eq!(g.decide(&r, 0), Decision::RequireConfirm("kill_switch"));
    }
    #[test]
    fn rate_limit_interval_and_minute_cap() {
        let cfg = ClickConfig {
            mode: ClickMode::AllExceptDenied,
            max_clicks_per_minute: 2,
            min_interval_ms: 800,
            ..ClickConfig::default()
        };
        let mut g = ClickGate::new(cfg);
        assert_eq!(
            g.decide(&req("files", "Abrir"), 0),
            Decision::AllowAutonomous
        );
        assert_eq!(
            g.decide(&req("files", "Abrir"), 100),
            Decision::RequireConfirm("rate_limit_interval")
        );
        assert_eq!(
            g.decide(&req("files", "Abrir"), 1_000),
            Decision::AllowAutonomous
        );
        assert_eq!(
            g.decide(&req("files", "Abrir"), 2_000),
            Decision::RequireConfirm("rate_limit_per_minute")
        );
        // janela desliza: depois de 60s libera
        assert_eq!(
            g.decide(&req("files", "Abrir"), 61_000),
            Decision::AllowAutonomous
        );
    }
    #[test]
    fn audit_redacts_digits_and_omits_title() {
        let line = audit_line(
            1,
            &req("files", "Conta 12345678"),
            &Decision::AllowAutonomous,
        );
        assert!(line.contains("\"label\":\"Conta ###\""), "{line}");
        assert!(!line.contains("1234"));
    }
}
