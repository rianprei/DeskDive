//! Runtime wiring for the frente 7 click gate: kill-switch probing
//! (checked on every click, no restart) and the redacted audit sink.
//! The gate itself (`click_gate`) stays pure and dependency-free.

use super::click_gate::ClickGate;
use std::sync::{Arc, Mutex};

/// Shared gate handle (rate-limit state across sessions). Manual
/// `Debug` because the pure `click_gate` module stays untouched.
#[derive(Clone)]
pub struct SharedClickGate(pub Arc<Mutex<ClickGate>>);

impl std::fmt::Debug for SharedClickGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedClickGate")
    }
}

use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Kill-switch file; `DESKDIVE_CLICK_DISABLED_FILE` overrides the
/// default `~/.config/deskdive/CLICK_DISABLED` (tests/proof harness).
pub fn kill_switch_file() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("DESKDIVE_CLICK_DISABLED_FILE") {
        return Some(PathBuf::from(path));
    }
    std::env::home_dir().map(|home| home.join(".config/deskdive/CLICK_DISABLED"))
}

/// Active when env `DESKDIVE_CLICK_KILL=1` or the kill-switch file
/// exists. Probed fresh on every click so toggling needs no restart.
pub fn kill_switch_active() -> bool {
    kill_switch_active_with(
        std::env::var("DESKDIVE_CLICK_KILL").ok().as_deref(),
        kill_switch_file().as_deref(),
    )
}

pub fn kill_switch_active_with(env: Option<&str>, file: Option<&Path>) -> bool {
    env == Some("1") || file.is_some_and(Path::exists)
}

/// Wall-clock milliseconds; the gate only needs a common epoch for
/// its sliding rate-limit window.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Append one redacted audit line (see `click_gate::audit_line`:
/// no window title, no screen text, label truncated/masked).
pub fn append_audit(path: &Path, line: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_switch_env_or_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("CLICK_DISABLED");
        assert!(!kill_switch_active_with(None, Some(&file)));
        assert!(kill_switch_active_with(Some("1"), Some(&file)));
        assert!(!kill_switch_active_with(Some("0"), None));
        std::fs::write(&file, "").unwrap();
        assert!(kill_switch_active_with(None, Some(&file)));
    }

    #[test]
    fn audit_appends_and_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/click-audit.jsonl");
        append_audit(&path, "{\"a\":1}").unwrap();
        append_audit(&path, "{\"b\":2}").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"a\":1}\n{\"b\":2}\n"
        );
    }
}
