#[cfg(all(target_os = "linux", feature = "a11y"))]
pub mod a11y;
pub mod audio;
pub mod bench;
pub mod cli;
pub mod config;
pub mod connect;
pub mod control;
pub mod daemon;
pub mod desktop;
pub mod diagnostics;
pub mod frame;
pub mod host;
pub mod i18n;
pub mod mcp;
pub mod models;
pub mod overlay;
pub mod review_policy;
#[cfg(target_os = "linux")]
pub mod session;
pub mod telemetry;
pub mod tray;
pub mod tts_barge;
pub mod tui;
#[rustfmt::skip]
pub mod ui_copy;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/fixtures/xvfb.rs"]
mod xvfb;
