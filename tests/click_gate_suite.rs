//! Frente 7: `[click]` config parsing + gate decisions + audit.
use deskdive::{
    config::{AppConfig, ClickModeSetting},
    control::click_gate::{ClickGate, ClickRequest, Decision, audit_line},
};

fn config(click: &str) -> AppConfig {
    AppConfig::from_toml_str(&format!(
        "version = 1\n[routing]\nspeech = \"disabled\"\nbrain = \"disabled\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n{click}"
    ))
    .expect("config parses")
}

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

#[test]
fn absent_section_is_none_and_present_defaults_to_confirm() {
    assert!(config("").click.is_none());
    let click = config("[click]\n").click.expect("section present");
    assert_eq!(click.mode, ClickModeSetting::Confirm);
    assert_eq!(click.max_clicks_per_minute, 10);
    assert_eq!(click.min_interval_ms, 800);
    let mut gate = ClickGate::new(click.gate_config());
    assert_eq!(
        gate.decide(&req("deskdive-test", "Marcador GIRASSOL"), 0),
        Decision::RequireConfirm("mode_confirm")
    );
}

#[test]
fn allowlist_proof_cases() {
    let click = config(
        "[click]\nmode = \"allowlist\"\nallowed_apps = [\"deskdive-test\"]\nexcluded_apps = [\"bank\"]\n",
    )
    .click
    .unwrap();
    // Built-in denied list is merged even when config adds none.
    assert!(
        click
            .gate_config()
            .denied_apps
            .iter()
            .any(|a| a == "keepassxc")
    );
    let mut gate = ClickGate::new(click.gate_config());
    // (a) benign allowlisted -> autonomous
    assert_eq!(
        gate.decide(&req("deskdive-test", "Marcador GIRASSOL"), 0),
        Decision::AllowAutonomous
    );
    // (b) destructive label -> confirm
    assert_eq!(
        gate.decide(&req("deskdive-test", "Excluir"), 1_000),
        Decision::RequireConfirm("destructive_label")
    );
    // (c) outside allowlist / excluded -> confirm
    assert_eq!(
        gate.decide(&req("firefox", "Abrir"), 2_000),
        Decision::RequireConfirm("not_in_allowlist")
    );
    assert_eq!(
        gate.decide(&req("mybank", "Extrato"), 3_000),
        Decision::RequireConfirm("excluded_app")
    );
    // (d) denied fake -> deny
    assert_eq!(
        gate.decide(&req("keepassxc", "Desbloquear"), 4_000),
        Decision::Deny("denied_app")
    );
    // (e) kill-switch -> confirm
    let mut killed = req("deskdive-test", "Marcador GIRASSOL");
    killed.kill_switch_active = true;
    assert_eq!(
        gate.decide(&killed, 5_000),
        Decision::RequireConfirm("kill_switch")
    );
    // (f) burst inside min interval -> rate-limit confirm
    assert_eq!(
        gate.decide(&req("deskdive-test", "Marcador GIRASSOL"), 5_100),
        Decision::AllowAutonomous
    );
    assert_eq!(
        gate.decide(&req("deskdive-test", "Marcador GIRASSOL"), 5_200),
        Decision::RequireConfirm("rate_limit_interval")
    );
}

#[test]
fn audit_line_is_redacted() {
    // (g) digits masked, no title field at all
    let line = audit_line(
        1,
        &req("deskdive-test", "Conta 12345678"),
        &Decision::AllowAutonomous,
    );
    assert!(line.contains("\"label\":\"Conta ###\""), "{line}");
    assert!(!line.contains("1234") && !line.contains("title"), "{line}");
}
