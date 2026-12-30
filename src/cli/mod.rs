//! Terminal command contracts. The current executable remains in `main.rs`.

use crate::{
    config::{AppConfig, HudAnchor, HudStyle, MemoryStore, SkinId},
    connect::{self, ConnectOutcome, HostKind},
    daemon::{DaemonIpc, IpcRequest, IpcResponse, JobRef},
    desktop::DesktopBackend,
    diagnostics::{self, HudSelfCheck},
    i18n::Locale,
    overlay::{self, Overlay, OverlayError},
    telemetry::{HistoryRecord, JsonlLedger, UsageSummary},
};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
fn parse_locale(s: &str) -> Result<Locale, &'static str> {
    Locale::from_tag(s).ok_or("unsupported locale")
}
fn parse_enum<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, String> {
    serde_json::from_value(s.into()).map_err(|e| e.to_string())
}
macro_rules! examples {
    ($($command:literal),+ $(,)?) => {
        concat!("EXAMPLES", $("\n  deskdive ", $command,)+ "\n\nDocumentation  ", env!("CARGO_PKG_HOMEPAGE"))
    };
}

#[derive(Parser)]
#[command(name="deskdive", version, color=clap::ColorChoice::Never, about = "Control your desktop with text or voice.",
    after_help = examples!("doctor", "run --text-only", "mcp --print-config"))]
pub struct Cli {
    #[arg(long, global = true)]
    /// Emit one machine-readable JSON result.
    pub json: bool,
    #[arg(long,global=true,value_parser=parse_locale)]
    pub locale: Option<Locale>,
    #[arg(long,global=true,value_parser=parse_enum::<HudAnchor>)]
    pub hud_anchor: Option<HudAnchor>,
    #[arg(long,global=true,value_parser=parse_enum::<HudStyle>)]
    pub hud_style: Option<HudStyle>,
    #[arg(long, global = true)]
    pub skin: Option<SkinId>,
    /// Load model routes and profiles from a TOML file.
    #[arg(long, global = true, value_name = "TOML")]
    pub config: Option<PathBuf>,

    /// Distance in pixels from the top of the display to the HUD pill.
    /// Raise it on notched displays so the pill clears the camera housing
    /// (for example 72 on a 2x MacBook Pro). Clamped inside the display.
    #[arg(long, global = true, value_name = "PX", default_value_t = overlay::DEFAULT_TOP_OFFSET)]
    pub hud_top_offset: u32,

    /// Override automatic HUD scaling (0.5 to 3.0).
    #[arg(long, global = true, value_name = "FACTOR", value_parser = hud_scale)]
    pub hud_scale: Option<f32>,

    /// Display server to use. Normally detected automatically.
    #[cfg(target_os = "linux")]
    #[arg(long, global = true, value_name = "wayland|x11|hybrid")]
    pub session: Option<crate::session::Session>,

    /// Forget a display server choice saved at the prompt, then continue.
    #[cfg(target_os = "linux")]
    #[arg(long, global = true)]
    pub forget_session: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// When `deskdive mcp` keeps its HUD on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Hud {
    /// From start to exit. A stopped session leaves the Stopped Pill up.
    #[default]
    Always,
    /// Only while the session is in use.
    Auto,
}

#[derive(Subcommand)]
pub enum Command {
    /// Inspect or explicitly migrate the settings file.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage named inference providers and role assignments.
    #[command(subcommand)]
    Provider(ProviderCommand),
    /// Manage the private credentials file.
    #[command(subcommand)]
    Credential(CredentialCommand),
    /// Open the terminal console.
    Ui,
    #[command(subcommand)]
    /// Manage the resident daemon.
    Daemon(DaemonCommand),
    /// Manage persistent profile memory.
    Memory {
        #[command(subcommand)]
        action: Option<MemoryCommand>,
    },
    #[command(subcommand)]
    /// Inspect or control the active session.
    Session(SessionCommand),
    /// List agents, submit prompts or cancel a job.
    Uplink {
        #[command(subcommand)]
        action: Option<UplinkCommand>,
    },
    /// Register DeskDive with a host.
    Connect {
        host: HostKind,
        #[arg(long)]
        host_config: Option<PathBuf>,
    },
    /// Remove the DeskDive registration.
    Disconnect {
        host: HostKind,
        #[arg(long)]
        host_config: Option<PathBuf>,
    },
    /// Summarize token usage and cost.
    Usage {
        #[arg(long, default_value_t = 1)]
        days: usize,
    },
    /// List recorded sessions.
    History {
        #[arg(long, default_value_t = 1)]
        days: usize,
    },
    /// Check capture, HUD and input monitoring locally.
    SelfCheck,
    /// Start an interactive session. Type quit or press Escape twice to stop.
    ///
    /// With no configuration file, voice uses Gemini Live when available.
    /// Typed sessions prefer DeepSeek. Set GEMINI_API_KEY or DEEPSEEK_API_KEY
    /// in your environment or ~/.config/deskdive/env. The selected model
    /// receives your commands and screen captures when a display is connected.
    #[command(after_help = examples!("run", "run --text-only --prompt \"Describe the active window.\""))]
    Run {
        /// Start with this command.
        #[arg(long, value_name = "TEXT")]
        prompt: Option<String>,
        /// Disable microphone input and audio playback.
        #[arg(long)]
        text_only: bool,
        /// Trace standalone Brain requests, actions and results on stderr. May show sensitive text.
        #[arg(long)]
        dev: bool,
        /// Hide the HUD. With no display, only conversation is available.
        #[arg(long)]
        headless: bool,
    },
    /// Check the desktop, audio tools, local workers and model configuration.
    #[command(after_help = examples!("doctor --all-routes", "doctor --json | jq .", "doctor --config deskdive.example.toml"))]
    Doctor {
        /// Request an authenticated realtime handshake instead of the public probe.
        #[arg(long)]
        auth: bool,
        /// Check inactive providers, audio tools, and local GPU workers in addition to active routes.
        #[arg(long)]
        all_routes: bool,
    },
    /// Measure capture and selected models. Writes JSONL, JSON and CSV reports.
    #[command(after_help = examples!("bench --output runs/local", "bench --output runs/local --json | jq ."))]
    Bench {
        /// Directory for the benchmark reports.
        #[arg(long, value_name = "DIR")]
        output: PathBuf,
        /// Include OS-GUI-20. This moves the pointer and draws on the desktop.
        #[arg(long)]
        gui: bool,
    },
    /// Serve desktop tools over line-delimited JSON-RPC on standard I/O.
    #[command(after_help = examples!("mcp --print-config", "mcp --headless", "mcp --config deskdive.example.toml"))]
    Mcp {
        /// Print an OpenCode stdio server configuration and exit.
        #[arg(long)]
        print_config: bool,
        /// Hide the HUD while keeping desktop tools available on a connected display.
        #[arg(long)]
        headless: bool,
        /// When the HUD is on screen. `auto` shows it once a tool uses the
        /// desktop and takes it away again when the session is stopped.
        #[arg(long, value_enum, default_value_t = Hud::Always)]
        hud: Hud,
    },
    /// Semantic desktop eye/hand over AT-SPI2: find and act without coordinates.
    #[cfg(all(target_os = "linux", feature = "a11y"))]
    #[command(subcommand, after_help = examples!("a11y find Relogio --app plasmashell", "a11y act Relogio --app plasmashell", "a11y marks --out /tmp/marks.png --ocr"))]
    A11y(A11yCommand),
    /// Register this executable's KDE desktop entry for KWin Wayland permissions.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[command(after_help = examples!("register", "register --overwrite"))]
    Register {
        /// Update an existing deskdive.desktop entry instead of refusing.
        #[arg(long)]
        overwrite: bool,
    },
}

fn hud_scale(value: &str) -> Result<f32, &'static str> {
    value
        .parse::<f32>()
        .ok()
        .filter(|v| (0.5..=3.0).contains(v))
        .ok_or("expected a finite HUD scale from 0.5 to 3.0")
}

impl Cli {
    pub fn hud_options(&self, config: &AppConfig) -> overlay::HudOptions {
        let ui = &config.ui;
        overlay::HudOptions {
            top_offset: self.hud_top_offset,
            scale: self.hud_scale.or(ui.hud_scale),
            anchor: self.hud_anchor.unwrap_or(ui.hud_anchor),
            style: self.hud_style.unwrap_or(ui.hud_style),
            skin: self.skin.clone().unwrap_or_else(|| ui.skin.clone()),
            locale: self
                .locale
                .or_else(|| ui.locale.as_deref().and_then(Locale::from_tag))
                .unwrap_or_else(Locale::detect_system),
            monitor_id: config.control.monitor_id.clone(),
            ..Default::default()
        }
    }
}
#[cfg(all(target_os = "linux", feature = "a11y"))]
#[derive(Subcommand)]
pub enum A11yCommand {
    /// List applications registered on the AT-SPI bus.
    Apps,
    /// Dump the bounded accessibility tree (browsers excluded unless named).
    Tree {
        #[arg(long)]
        app: Option<String>,
        #[arg(long, default_value_t = 14)]
        max_depth: usize,
        #[arg(long, default_value_t = 4000)]
        limit: usize,
    },
    /// Find elements by name/role/app substring.
    Find {
        query: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Perform a toolkit action (Press by default) with no coordinates.
    /// Ambiguous matches are refused unless --index picks one.
    Act {
        query: String,
        #[arg(long)]
        app: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        action: Option<String>,
        #[arg(long)]
        index: Option<usize>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Set-of-marks: number visible elements over a screenshot.
    Marks {
        #[arg(long)]
        app: Option<String>,
        /// Existing screenshot PNG; captures silently when omitted.
        #[arg(long)]
        image: Option<PathBuf>,
        /// Annotated output PNG.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Merge OCR word boxes where AT-SPI has none.
        #[arg(long)]
        ocr: bool,
        /// Template image to locate by correlation.
        #[arg(long)]
        template: Option<PathBuf>,
        #[arg(long, default_value_t = 120)]
        limit: usize,
    },
    /// Window geometry from KWin scripting (read-only).
    Windows,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    Show,
    /// Preview the unified diff or apply it after saving a private backup.
    #[command(group(clap::ArgGroup::new("operation").required(true).args(["preview", "apply"])))]
    Migrate {
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(clap::Args)]
pub struct ProviderFields {
    #[arg(long)]
    kind: Option<String>,
    #[arg(long)]
    protocol: Option<String>,
    #[arg(long)]
    endpoint: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    api_key_env: Option<String>,
    #[arg(long)]
    credential_name: Option<String>,
    #[arg(long, action = clap::ArgAction::Set)]
    thinking: Option<bool>,
    #[arg(long = "header", value_name = "NAME=VALUE", action = clap::ArgAction::Append)]
    headers: Vec<String>,
}

#[derive(Subcommand)]
pub enum ProviderCommand {
    List,
    Add {
        name: String,
        #[command(flatten)]
        fields: ProviderFields,
    },
    Edit {
        name: String,
        #[arg(long)]
        rename: Option<String>,
        #[command(flatten)]
        fields: ProviderFields,
    },
    Remove {
        name: String,
    },
    Route {
        #[arg(value_parser = ["speech", "brain", "decide", "motor", "verify"])]
        role: String,
        provider: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Check connectivity without sending credentials.
    Test {
        name: String,
        #[arg(long, value_parser = ["speech", "brain", "decide", "motor", "verify"])]
        role: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum CredentialCommand {
    List,
    /// Read a single secret from standard input, never from process arguments.
    Set {
        name: String,
        #[arg(long)]
        stdin: bool,
    },
    Remove {
        name: String,
    },
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    Run,
    Start,
    Stop,
    Status,
    Logs,
}
#[derive(Subcommand, Default)]
pub enum MemoryCommand {
    #[default]
    List,
    Add {
        entry: String,
    },
    Forget {
        index: usize,
    },
    Edit {
        #[arg(long)]
        editor: Option<String>,
    },
    Reload,
}
#[derive(Subcommand)]
pub enum SessionCommand {
    Status,
    /// Submit a task to the resident daemon over local IPC and wait for
    /// its reply. This is the programmatic channel for external agents:
    /// no typing into a terminal or the HUD, no voice. The turn runs in
    /// the same control loop (tools, HUD, click review gate) as a
    /// spoken or typed command.
    Prompt {
        /// Seconds to wait for the turn to finish (clamped to 1..=3600).
        #[arg(long, default_value_t = 600)]
        timeout_secs: u64,
        /// Task text for the resident session.
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    Reset,
    Pause,
    Resume,
    Stop,
}
#[derive(Subcommand, Default)]
pub enum UplinkCommand {
    #[default]
    List,
    Prompt {
        name: String,
        text: String,
    },
    Cancel {
        job_ref: uuid::Uuid,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum BareLaunchAction {
    Ui,
    Usage,
}
pub fn decide_bare_launch(stdin_tty: bool, stdout_tty: bool) -> BareLaunchAction {
    if stdin_tty && stdout_tty {
        BareLaunchAction::Ui
    } else {
        BareLaunchAction::Usage
    }
}
pub fn bare_command() -> Result<Command, ExitStatusCode> {
    use std::io::IsTerminal;
    match decide_bare_launch(io::stdin().is_terminal(), io::stdout().is_terminal()) {
        BareLaunchAction::Ui => Ok(Command::Ui),
        BareLaunchAction::Usage => {
            eprintln!("usage: deskdive <command> [options] (see --help)");
            Err(ExitStatusCode::Usage)
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitStatusCode {
    Ok = 0,
    Runtime = 1,
    Usage = 2,
    Config = 3,
    Unavailable = 4,
    Blocked = 5,
    SigInt = 130,
    SigTerm = 143,
}
impl From<ExitStatusCode> for std::process::ExitCode {
    fn from(code: ExitStatusCode) -> Self {
        Self::from(code as u8)
    }
}
impl ExitStatusCode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Runtime => "runtime",
            Self::Usage => "usage",
            Self::Config => "config",
            Self::Unavailable => "unavailable",
            Self::Blocked => "blocked",
            Self::SigInt => "interrupted",
            Self::SigTerm => "terminated",
        }
    }
}

pub fn machine_error(code: ExitStatusCode) -> String {
    format!("error: {}", code.name())
}
pub fn write_json(mut writer: impl Write, data: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut writer, data)?;
    writeln!(writer)
}
pub fn print_result(data: &impl Serialize, json: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if json {
        return write_json(out, data);
    }
    let value = serde_json::to_value(data)?;
    fn fields(out: &mut impl Write, v: &serde_json::Value) -> io::Result<()> {
        match v {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    write!(out, "{k:<24} ")?;
                    fields(out, v)?;
                }
            }
            serde_json::Value::Array(rows) => {
                writeln!(out)?;
                for row in rows {
                    fields(out, row)?;
                }
            }
            serde_json::Value::String(s) => writeln!(out, "{}", s.replace(char::is_control, " "))?,
            _ => writeln!(out, "{v}")?,
        }
        Ok(())
    }
    fields(&mut out, &value)
}
pub fn report_error(code: ExitStatusCode) -> std::process::ExitCode {
    eprintln!("{}", machine_error(code));
    code.into()
}

pub async fn dispatch_session(
    ipc: &dyn DaemonIpc,
    action: SessionCommand,
) -> io::Result<IpcResponse> {
    match action {
        SessionCommand::Prompt { text, .. } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty_prompt"));
            }
            // Negotiate first, exactly like IpcHost::prompt: only a daemon
            // advertising prompt_reply gets PromptWithReport, pinned to
            // that instance by nonce so a replaced daemon never runs it.
            // A failed or uncertain reply is never replayed.
            let instance = match ipc.request(IpcRequest::Status).await? {
                IpcResponse::Status(status) if status.prompt_reply => status.instance,
                IpcResponse::Status(_) => None,
                _ => {
                    return Err(io::Error::other("unexpected IPC status response"));
                }
            };
            match instance {
                Some(instance) => {
                    ipc.request(IpcRequest::PromptWithReport {
                        text,
                        nonce: instance.nonce,
                    })
                    .await
                }
                None => ipc.request(IpcRequest::Prompt { text }).await,
            }
        }
        SessionCommand::Status => ipc.request(IpcRequest::Status).await,
        SessionCommand::Pause => ipc.request(IpcRequest::Pause).await,
        SessionCommand::Resume => ipc.request(IpcRequest::Resume).await,
        SessionCommand::Stop => ipc.request(IpcRequest::Stop).await,
        SessionCommand::Reset => ipc.request(IpcRequest::ResetSession).await,
    }
}
pub async fn dispatch_uplink(
    ipc: &dyn DaemonIpc,
    action: UplinkCommand,
) -> io::Result<IpcResponse> {
    ipc.request(match action {
        UplinkCommand::List => IpcRequest::UplinkList,
        UplinkCommand::Prompt { name, text } => IpcRequest::UplinkPrompt { name, text },
        UplinkCommand::Cancel { job_ref } => IpcRequest::UplinkCancel {
            job_ref: JobRef(job_ref),
        },
    })
    .await
}
pub async fn dispatch_memory(
    ipc: &dyn DaemonIpc,
    store: &MemoryStore,
    action: MemoryCommand,
) -> io::Result<IpcResponse> {
    let snapshot = store.load()?;
    let profile = Some(snapshot.profile);
    let request = match action {
        MemoryCommand::List => IpcRequest::MemoryRead { profile },
        MemoryCommand::Add { entry } => IpcRequest::MemoryAppend { profile, entry },
        MemoryCommand::Forget { index } => IpcRequest::MemoryForget {
            profile,
            revision: Some(snapshot.revision),
            index,
        },
        MemoryCommand::Edit { editor } => {
            let editor = editor
                .or_else(|| std::env::var("EDITOR").ok())
                .ok_or_else(|| io::Error::other("set EDITOR or --editor"))?;
            store.edit_in_editor(&editor)?;
            IpcRequest::MemoryReload
        }
        MemoryCommand::Reload => IpcRequest::MemoryReload,
    };
    match ipc.request(request.clone()).await {
        // No listener means no mutation could have been sent. Never replay
        // a request after an ambiguous timeout or transport failure.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            let saved = match request {
                IpcRequest::MemoryAppend { entry, .. } => store.append(&entry)?,
                IpcRequest::MemoryForget {
                    revision, index, ..
                } => store.forget(revision, index)?,
                IpcRequest::MemoryRead { .. } | IpcRequest::MemoryReload => store.load()?,
                _ => unreachable!(),
            };
            Ok(IpcResponse::Memory {
                profile: saved.profile,
                revision: saved.revision,
                entries: saved.text.lines().map(str::to_owned).collect(),
            })
        }
        result => result,
    }
}
pub fn dispatch_usage(ledger: &JsonlLedger, days: usize) -> io::Result<UsageSummary> {
    ledger.usage_summary(days)
}
pub fn dispatch_history(ledger: &JsonlLedger, days: usize) -> io::Result<Vec<HistoryRecord>> {
    ledger.history_records(days)
}
pub fn dispatch_connect(
    host: HostKind,
    binary: Option<&Path>,
    path: Option<&Path>,
) -> io::Result<ConnectOutcome> {
    match binary {
        Some(bin) => connect::connect(host, bin, path),
        None => connect::disconnect(host, path),
    }
}
pub async fn dispatch_self_check(
    desktop: &dyn DesktopBackend,
    overlay: &dyn Overlay,
) -> Result<HudSelfCheck, OverlayError> {
    diagnostics::hud_self_check(desktop, overlay).await
}

mod management;
pub use management::{
    DaemonProcess, ManagementError, dispatch_config, dispatch_credentials, dispatch_daemon,
    dispatch_management, dispatch_provider, ipc_management_output, ipc_output,
    ipc_permission_denied_detail, ipc_permission_denied_error,
};
