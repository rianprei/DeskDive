//! Public checks send no credentials. Only --auth opens authenticated realtime sessions.
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

#[cfg(target_os = "linux")]
use deskdive::desktop::DesktopBackend;
use deskdive::{
    config::{AppConfig, CredentialsStore, EnvFileStore},
    desktop::CaptureRequest,
    models::ModelError,
    overlay::{self, PillState, Scene},
};
use futures::{FutureExt, StreamExt};
use serde::Serialize;
use tokio::{process::Command, time::timeout};
use url::Url;

#[derive(Serialize)]
struct Check {
    name: String,
    ok: bool,
    detail: String,
    fix: Option<String>,
}

#[derive(Default)]
pub(crate) struct Report(Vec<Check>);

impl Report {
    fn check(
        &mut self,
        name: impl Into<String>,
        ok: bool,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) {
        self.0.push(Check {
            name: name.into(),
            ok,
            detail: detail.into(),
            fix: (!ok).then(|| fix.into()),
        });
    }

    fn print(&self, json: bool) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if json {
            let mut next = Vec::new();
            for fix in self.0.iter().filter_map(|c| c.fix.as_deref()) {
                if !next.contains(&fix) {
                    next.push(fix);
                }
            }
            let status = if next.is_empty() { "ok" } else { "issues" };
            if next.is_empty() {
                next.push("deskdive run --text-only");
            }
            serde_json::to_writer(
                &mut out,
                &serde_json::json!({
                    "status":status, "checks":self.0, "next_steps":next
                }),
            )?;
            return writeln!(out);
        }
        writeln!(out, "DeskDive diagnostics")?;
        for check in &self.0 {
            let status = if check.ok { "ok" } else { "missing" };
            writeln!(out, "[{status}] {} {}", check.name, check.detail)?;
            if let Some(fix) = &check.fix {
                writeln!(out, "  Fix: {fix}")?;
            }
        }
        Ok(())
    }
}

async fn executable(command: &mut Command) -> bool {
    let probe = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(timeout(Duration::from_secs(3), probe).await, Ok(Ok(status)) if status.success())
}

/// Captured output for probes whose answer is text, under the same 3 s bound.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
async fn stdout_of(command: &mut Command) -> Option<String> {
    let probe = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    match timeout(Duration::from_secs(3), probe).await {
        Ok(Ok(output)) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        _ => None,
    }
}

/// One definition of a worker interpreter, so a check and the hint beside it
/// cannot disagree about where the virtualenv lives.
fn venv_python(directory: &str) -> PathBuf {
    Path::new(directory).join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    })
}

/// Grounder ships a script rather than a module and shares the VLX environment.
fn grounder_hint() -> String {
    format!(
        "{} engine/grounder/serve.py --model Qwen/Qwen3.5-4B",
        venv_python("engine/vlx/.venv").display()
    )
}

fn dexter_hint() -> String {
    format!(
        "cd engine/dexter; {} -m deskdive_dexter --model-dir {} --device cuda:0",
        venv_python(".venv").display(),
        model_dir_variable("DEXTER_MODEL_DIR")
    )
}

fn vlx_hint() -> String {
    format!(
        "cd engine/vlx; {} -m deskdive_vlx --model-dir {} --device cuda:0",
        venv_python(".venv").display(),
        model_dir_variable("VLX_MODEL_DIR")
    )
}

fn model_dir_variable(name: &str) -> String {
    if cfg!(windows) {
        format!("\"$env:{name}\"")
    } else {
        format!("\"${name}\"")
    }
}

async fn worker(report: &mut Report, name: &str, minor: u8, modules: &str, hint: String) {
    let directory = format!("engine/{name}/.venv");
    // Installed binaries must never probe paths on the build machine.
    let python = venv_python(&directory);
    // Do not import CUDA or load weights in the diagnostic process.
    let check = format!(
        "import sys, importlib.util as u; sys.exit(0 if sys.version_info[:2] == (3,{minor}) and all(u.find_spec(m) for m in '{modules}'.split()) else 1)"
    );
    let ok = executable(Command::new(&python).args(["-I", "-c", &check])).await;
    let setup = if python.exists() {
        String::new()
    } else if cfg!(windows) {
        format!("py -3.{minor} -m venv {directory} && ")
    } else {
        format!("python3.{minor} -m venv {directory} && ")
    };
    let fix = format!(
        "{setup}{} -m pip install -r engine/{name}/requirements.txt; run: {hint}",
        python.display()
    );
    report.check(
        directory,
        ok,
        format!("(optional Python 3.{minor} worker)"),
        fix,
    );
}

#[cfg(target_os = "linux")]
const DISPLAY_FIX: &str = "xvfb-run -a deskdive doctor";
#[cfg(not(target_os = "linux"))]
const DISPLAY_FIX: &str = "deskdive run --headless --text-only";

#[cfg(target_os = "linux")]
/// Returns whether the server is XWayland, which an explicit `--session x11`
/// does not reveal.
fn extensions(report: &mut Report) -> bool {
    use x11rb::protocol::xproto::ConnectionExt;
    let Ok((conn, _)) = x11rb::connect(None) else {
        return false;
    };
    let present = |name: &str| {
        conn.query_extension(name.as_bytes())
            .is_ok_and(|reply| reply.reply().is_ok_and(|r| r.present))
    };
    for name in [
        "RANDR",
        "MIT-SHM",
        "XTEST",
        "XInputExtension",
        "SHAPE",
        "RENDER",
        "XFIXES",
        "Composite",
        "XKEYBOARD",
    ] {
        let available = present(name);
        report.check(
            format!("X11 {name}"),
            available,
            if available {
                "available"
            } else {
                "unavailable on this server"
            },
            DISPLAY_FIX,
        );
    }
    present("XWAYLAND")
}

/// XWayland's root holds no native Wayland windows, so its capture can succeed
/// with nothing in it. On a real X11 server a black screen is a valid frame.
/// Only called for the pure X11 backend: hybrid capture is native Wayland,
/// so a black hybrid frame is not an XWayland frame.
fn x11_image(report: &mut Report, xwayland: bool, frame: &image::RgbaImage) {
    if xwayland && deskdive::frame::is_blank(frame) {
        report.check(
            "X11 image",
            false,
            "the captured XWayland frame is entirely black",
            "use --session wayland for capture. XWayland cannot see native Wayland windows",
        );
    }
}

/// Advertised device types are not a grant. Never open a RemoteDesktop
/// session to diagnose the compositor.
#[cfg(all(target_os = "linux", feature = "wayland"))]
async fn remote_desktop_devices() -> Option<u32> {
    let get = async {
        let bus = zbus::Connection::session().await.ok()?;
        let reply = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(
                    "org.freedesktop.portal.RemoteDesktop",
                    "AvailableDeviceTypes",
                ),
            )
            .await
            .ok()?;
        let value: zbus::OwnedVariant = reply.body().deserialize().ok()?;
        u32::try_from(value).ok()
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), get)
        .await
        .ok()
        .flatten()
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
fn remote_desktop_detail(devices: Option<u32>) -> &'static str {
    const KEYBOARD: u32 = 1;
    const POINTER: u32 = 2;
    match devices.map(|v| v & (KEYBOARD | POINTER)) {
        Some(3) => "keyboard and pointer advertised",
        Some(KEYBOARD) => "only keyboard advertised",
        Some(POINTER) => "only pointer advertised",
        Some(_) => "neither keyboard nor pointer advertised",
        None => "could not query the RemoteDesktop portal",
    }
}

#[cfg(all(test, target_os = "linux", feature = "wayland"))]
#[test]
fn remote_desktop_reports_devices_without_inferring_a_grant() {
    assert_eq!(
        remote_desktop_detail(Some(7)),
        "keyboard and pointer advertised"
    );
    assert_eq!(remote_desktop_detail(Some(5)), "only keyboard advertised");
    assert_eq!(remote_desktop_detail(Some(2)), "only pointer advertised");
    assert_eq!(
        remote_desktop_detail(Some(4)),
        "neither keyboard nor pointer advertised"
    );
    assert_eq!(
        remote_desktop_detail(None),
        "could not query the RemoteDesktop portal"
    );
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
fn wayland_input_monitor(
    report: &mut Report,
    enabled: bool,
    probe: impl FnOnce() -> io::Result<usize>,
) {
    if !enabled {
        report.check(
            "Wayland input monitor",
            true,
            "disabled (opt-in via [control] wayland_monitor = true)",
            "",
        );
        return;
    }
    match probe() {
        Ok(count) => {
            let noun = if count == 1 { "device" } else { "devices" };
            report.check(
                "Wayland input monitor",
                true,
                format!("{count} readable evdev {noun} (verified Escape key, read-only probe)"),
                "",
            );
        }
        Err(err) => {
            let fix = if err.kind() == io::ErrorKind::PermissionDenied {
                "grant read access to /dev/input/event* (for example, add your user to the input group or configure a local udev ACL) for [control] wayland_monitor = true"
            } else {
                "attach a physical keyboard readable under /dev/input/event* or set [control] wayland_monitor = false"
            };
            report.check(
                "Wayland input monitor",
                false,
                format!("Wayland evdev: {err}"),
                fix,
            );
        }
    }
}

/// Probe the overlay independently, even if capture needs additional tools.
#[cfg(target_os = "linux")]
async fn wayland_display(
    report: &mut Report,
    request: CaptureRequest,
    _wayland_monitor: bool,
) -> Result<(), super::Error> {
    use deskdive::session::Session;
    let input = "native Wayland is capture-only. Guide cannot click or type";
    #[cfg(feature = "wayland")]
    let input = {
        use deskdive::desktop::wayland::CaptureTool;
        wayland_input_monitor(
            report,
            _wayland_monitor,
            deskdive::desktop::wayland::probe_evdev_monitor,
        );
        let shell = deskdive::desktop::wayland::has_layer_shell();
        let detail = match shell {
            Some(true) => {
                "zwlr_layer_shell_v1 available for a transparent, click-through Guide overlay"
            }
            Some(false) => {
                "no zwlr_layer_shell_v1 — capture + terminal/MCP mode only (typical on stock GNOME)"
            }
            None => "could not verify zwlr_layer_shell_v1 on the current compositor",
        };
        report.check(
            "Wayland overlay",
            shell == Some(true),
            detail,
            "use Guide/DryRun preview in the terminal or X11/wlroots for an on-screen overlay",
        );
        let tool = CaptureTool::detect();
        if tool == CaptureTool::KWin {
            let registration = deskdive::desktop::kwin::inspect_current();
            report.check(
                "KWin desktop entry",
                registration.ok,
                registration.detail,
                registration.fix.unwrap_or_default(),
            );
        }
        if tool == CaptureTool::Portal {
            format!(
                "{input}. RemoteDesktop: {} (no control requested)",
                remote_desktop_detail(remote_desktop_devices().await)
            )
        } else {
            input.to_owned()
        }
    };
    #[cfg(feature = "wayland")]
    let on_hyprland = deskdive::desktop::wayland::on_hyprland();
    #[cfg(not(feature = "wayland"))]
    let on_hyprland = false;
    if !on_hyprland {
        report.check(
            "Input injection",
            false,
            input,
            "use --session x11 to drive XWayland windows only",
        );
    }
    let fix = "use grim on wlroots, approve ScreenCast monitor sharing on GNOME, or run deskdive register on KDE Plasma";

    let desktop = match deskdive::desktop::desktop_for(Session::Wayland) {
        Ok(desktop) => desktop,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    let obs = match desktop.observe(request).await {
        Ok(obs) => obs,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    #[cfg(feature = "wayland")]
    if on_hyprland {
        hyprland_input(report, desktop.capabilities().input_injection);
    }
    let via = desktop.capture_backend().unwrap_or("Wayland capture");
    report.check("Wayland capture", true, format!("via {via}"), "");
    #[cfg(feature = "wayland")]
    if let Some(hint) =
        deskdive::desktop::wayland::WaylandDesktop::blank_capture_diagnostic(&obs.frame)
    {
        report.check(
            "Wayland image",
            false,
            "the captured frame is entirely black",
            hint,
        );
    }
    for m in &obs.monitors {
        let b = m.bounds;
        report.check(
            format!("Monitor {}", m.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.2}x{}",
                b.width,
                b.height,
                b.x,
                b.y,
                m.scale_factor,
                if m.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    Ok(())
}

/// Hyprland input is opt-in and leans on a few programs. Each missing one fails
/// differently, so name them all rather than only the first.
#[cfg(all(target_os = "linux", feature = "wayland"))]
fn hyprland_input(report: &mut Report, injection: bool) {
    let enabled = std::env::var("DESKDIVE_WAYLAND_INPUT").as_deref() == Ok("1");
    let writable = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .map_or_else(|e| e.to_string(), |_| "writable".into());
    report.check(
        "/dev/uinput",
        writable == "writable",
        format!("{writable} (clicks, scrolling and key chords)"),
        "give your user write access to /dev/uinput (a udev rule, or the input group)",
    );
    for (tool, purpose, package) in [
        ("wtype", "typing text", "wtype"),
        (
            "zenity",
            "confirmation dialogs; destructive actions are denied without it",
            "zenity",
        ),
        ("notify-send", "status notifications", "libnotify"),
    ] {
        let found = std::env::var_os("PATH")
            .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(tool).is_file()));
        report.check(tool, found, purpose, format!("install {package}"));
    }
    report.check(
        "Input injection",
        injection,
        match (injection, enabled) {
            (true, _) => "available on Hyprland",
            (false, false) => "off; it is opt-in on Hyprland",
            (false, true) => "enabled, but the virtual input device could not be created",
        },
        if enabled {
            "fix /dev/uinput above"
        } else {
            "DESKDIVE_WAYLAND_INPUT=1 deskdive doctor --session wayland"
        },
    );
}

async fn display(
    report: &mut Report,
    hud: overlay::HudOptions,
    request: CaptureRequest,
    _wayland_monitor: bool,
) -> Result<(), super::Error> {
    #[cfg(target_os = "linux")]
    let (desktop, x11_desktop, xwayland, xwayland_server): (
        std::sync::Arc<dyn DesktopBackend>,
        Option<deskdive::desktop::X11Desktop>,
        bool,
        bool,
    ) = {
        use deskdive::session::{self, Outcome, Session};
        let (xwayland, hybrid) = match session::resolve() {
            Outcome::Headless => {
                report.check(
                    "DISPLAY",
                    false,
                    "unset. Use a graphical session for desktop control.",
                    DISPLAY_FIX,
                );
                return Ok(());
            }
            Outcome::Unreachable { reason } => {
                report.check("Display session", false, reason, DISPLAY_FIX);
                return Ok(());
            }
            Outcome::NeedsChoice { reason, .. } => {
                report.check(
                    "Display session",
                    false,
                    reason,
                    "deskdive doctor --session wayland (or --session x11 / --session hybrid)",
                );
                return Ok(());
            }
            Outcome::Unsupported {
                session,
                how,
                reason,
            } => {
                report.check("Display session", true, format!("{session}, {how}"), "");
                report.check(
                    format!("{session} support"),
                    false,
                    reason,
                    "cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive",
                );
                return Ok(());
            }
            Outcome::Ready {
                session,
                how,
                control,
            } => {
                report.check("Display session", true, format!("{session}, {how}"), "");
                if let Some(note) = control.note {
                    report.check("Display control", true, note, "");
                }
                if control.backend == Session::Wayland {
                    return wayland_display(report, request, _wayland_monitor).await;
                }
                (
                    (session == Session::Wayland && control.backend == Session::X11)
                        || control.backend == Session::Hybrid,
                    control.backend == Session::Hybrid,
                )
            }
        };
        let display = std::env::var("DISPLAY").unwrap_or_default();
        if display.is_empty() {
            report.check(
                "DISPLAY",
                false,
                "unset. Use an X11 session for desktop control.",
                DISPLAY_FIX,
            );
            return Ok(());
        }
        if hybrid {
            let desktop = deskdive::desktop::desktop_for(Session::Hybrid)?;
            report.check("DISPLAY", true, display, "");
            // Hybrid capture is native Wayland, never the XWayland root, so
            // the black-frame check below must not fire for it.
            let _ = extensions(report);
            (desktop, None, xwayland, false)
        } else {
            let x11 = deskdive::desktop::X11Desktop::new()?;
            report.check("DISPLAY", true, display, "");
            let xwayland_server = extensions(report);
            let desktop: std::sync::Arc<dyn DesktopBackend> = std::sync::Arc::new(x11.clone());
            (desktop, Some(x11), xwayland, xwayland || xwayland_server)
        }
    };
    #[cfg(not(target_os = "linux"))]
    let (desktop, xwayland, xwayland_server) =
        (deskdive::desktop::platform_desktop()?, false, false);
    let caps = desktop.capabilities();
    let monitoring = caps.physical_input_monitoring
        && !matches!(
            desktop.events().next().now_or_never(),
            Some(None | Some(Err(_)))
        );
    report.check(
        if cfg!(target_os = "linux") {
            "XI2 physical input monitoring"
        } else {
            "Physical input monitoring"
        },
        monitoring,
        if monitoring { "active" } else { "unavailable" },
        DISPLAY_FIX,
    );
    report.check(
        "Input injection",
        caps.input_injection,
        if caps.input_injection {
            if xwayland {
                "available for XWayland windows only"
            } else {
                "available"
            }
        } else {
            "unavailable"
        },
        if xwayland {
            "deskdive doctor --session wayland (or sign in on Xorg)"
        } else {
            DISPLAY_FIX
        },
    );
    let obs = desktop.observe(request.clone()).await?;
    for m in &obs.monitors {
        let b = m.bounds;
        report.check(
            format!("Monitor {}", m.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.1} DPI ({:.2}x){}",
                b.width,
                b.height,
                b.x,
                b.y,
                m.scale_factor * 96.,
                m.scale_factor,
                if m.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    let overlay = overlay::platform_overlay_with_options(hud)?;
    overlay
        .present_hud(
            Scene {
                revision: 0,
                bounds: obs.bounds,
                shapes: vec![],
                pill: PillState::Ready,
            },
            Default::default(),
        )
        .await?;
    overlay.hide_for_capture().await?;
    let requested = overlay.hud_diagnostics().map(|(_, strategy)| strategy);
    let capture = desktop.observe(request).await;
    overlay.restore_after_capture().await?;
    // The guarded read may have retired a failed MIT-SHM segment.
    #[cfg(target_os = "linux")]
    if let Some(x11) = x11_desktop {
        report.check(
            "X11 capture",
            true,
            if x11.uses_shm() {
                "via MIT-SHM"
            } else {
                "via GetImage"
            },
            "",
        );
    } else if let Some(backend) = desktop.capture_backend() {
        report.check("Wayland capture", true, format!("via {backend}"), "");
    }
    let clean = capture?;
    // The guarded read has the HUD hidden or reconstructed away, so an
    // all-black frame here is the desktop itself, not our overlay.
    x11_image(report, xwayland_server, &clean.frame);
    let diag = overlay.hud_diagnostics();
    let mode = if let Some((scale, strategy)) = diag {
        report.check("HUD scale", true, format!("{scale:.2}x"), "");
        if requested == Some(overlay::CaptureStrategy::Reconstruct)
            && strategy == overlay::CaptureStrategy::Hide
        {
            "Reconstruct used the Hide fallback for this cycle check".to_owned()
        } else if strategy == overlay::CaptureStrategy::Hide && !caps.capture_exclusion {
            "Hide fallback capture cycle check (HUD hidden during capture)".to_owned()
        } else {
            format!("{strategy:?} capture cycle check")
        }
    } else {
        "No native HUD".to_owned()
    };
    let exclusion_ok = clean.bounds == obs.bounds
        && !clean.frame.is_empty()
        && (caps.capture_exclusion
            || matches!(
                diag,
                Some((
                    _,
                    overlay::CaptureStrategy::Native
                        | overlay::CaptureStrategy::Hide
                        | overlay::CaptureStrategy::Reconstruct
                ))
            ));
    report.check("Capture exclusion", exclusion_ok, mode, DISPLAY_FIX);
    Ok(())
}

fn key_fix(key: &str) -> String {
    if cfg!(windows) {
        format!(
            "$env:{key} = [System.Net.NetworkCredential]::new('', (Read-Host '{key}' -AsSecureString)).Password"
        )
    } else {
        format!("read -rs -p '{key} ' {key} && export {key}")
    }
}

use deskdive::diagnostics::PROBE_TIMEOUT;
pub use deskdive::diagnostics::{ProbeFailure, probe};

fn local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn selected_providers(
    config: &AppConfig,
    all_routes: bool,
) -> Result<Vec<(&str, deskdive::config::ProviderConfig)>, ModelError> {
    let mut selected = Vec::new();
    for (role, route) in config.routing.iter() {
        if let Some(provider) = config.active_provider(role, route)? {
            let resolved = (route.provider(), provider);
            if !selected.contains(&resolved) {
                selected.push(resolved);
            }
        }
    }
    if all_routes {
        for (name, provider) in &config.providers {
            if !selected.iter().any(|(active, _)| active == name) {
                selected.push((name, provider.clone()));
            }
        }
    }
    Ok(selected)
}

pub(crate) async fn models(
    report: &mut Report,
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
) -> Result<(), ModelError> {
    let selected = selected_providers(config, all_routes)?;
    let audio = all_routes || config.routing.speech.provider() != "disabled";
    let mut endpoints = BTreeSet::new();
    let mut dexter = all_routes;
    let mut vlx = all_routes;
    for (_, provider) in &selected {
        let profile = provider.profile();
        let key = profile.credential_env();
        let fix = key
            .map(key_fix)
            .unwrap_or_else(|| "Check provider credentials".into());
        let label = provider
            .credential_name
            .as_deref()
            .or(key)
            .unwrap_or("Credentials");
        match store.resolve(provider) {
            Ok((Some(_), _)) => report.check(label, true, "present", ""),
            Ok((None, _)) => {}
            Err(ModelError::MissingEnv { .. }) => report.check(label, false, "missing", fix),
            Err(_) => report.check(
                label,
                false,
                "credentials file unavailable",
                "Check credentials file ownership and permissions",
            ),
        }
        if matches!(
            profile.adapter.as_str(),
            "disabled" | "os" | "direct" | "passthrough"
        ) {
            continue;
        }
        let Ok(url) = profile.probe_url() else {
            report.check(
                "Provider endpoint",
                false,
                "missing",
                "Configure the provider endpoint",
            );
            continue;
        };
        if local(&url) {
            dexter |= profile.adapter == "vla-msgpack";
            vlx |= matches!(provider.kind.as_str(), "vlx" | "os_then_vlx");
        }
        // Public probes intentionally exclude model query parameters.
        let mut url = url;
        url.set_query(None);
        endpoints.insert(url);
    }
    #[cfg(target_os = "linux")]
    if audio {
        for program in ["arecord", "aplay"] {
            report.check(
                program,
                executable(Command::new(program).arg("--version")).await,
                "voice audio tool",
                "sudo apt-get install alsa-utils",
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = audio;
    if dexter {
        worker(
            report,
            "dexter",
            13,
            "torch transformers lerobot dexter_server vla_protocol msgpack websockets PIL",
            dexter_hint(),
        )
        .await;
    }
    if vlx {
        worker(
            report,
            "vlx",
            12,
            "torch transformers fla fastapi uvicorn PIL",
            format!("{} | grounder: {}", vlx_hint(), grounder_hint()),
        )
        .await;
    }
    if dexter || vlx {
        report.check(
            "nvidia-smi",
            executable(Command::new("nvidia-smi").arg("-L")).await,
            "CUDA workers",
            "Check local worker GPU drivers",
        );
    }
    let probes = endpoints.into_iter().map(|url| async move {
        let result = probe(&url).await;
        (url.origin().ascii_serialization(), result)
    });
    for (origin, result) in futures::future::join_all(probes).await {
        match result {
            Ok(()) => report.check(origin, true, "connected", ""),
            Err(error) => report.check(
                origin,
                false,
                error.to_string(),
                match error {
                    ProbeFailure::Status(401 | 403) | ProbeFailure::WebSocketStatus(401 | 403) => {
                        "Check provider authentication"
                    }
                    _ => "Check the configured provider endpoint and network",
                },
            ),
        }
    }
    Ok(())
}

fn desktop_error_fix(message: &str) -> &'static str {
    if message.contains("GNOME XWayland") || message.contains("--session wayland") {
        "deskdive doctor --session wayland (or sign in on Xorg with --session x11)"
    } else {
        DISPLAY_FIX
    }
}

pub async fn run_with_options(
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    config.validate()?;
    let mut report = Report::default();
    let request = CaptureRequest {
        monitor_id: config.control.monitor_id.clone(),
        ..Default::default()
    };
    if let Err(e) = display(&mut report, hud, request, config.control.wayland_monitor).await {
        let message = e.to_string();
        let fix = desktop_error_fix(&message);
        report.check("Desktop", false, message, fix);
    }
    models(&mut report, config, store, all_routes).await?;
    gpu(&mut report).await;
    report.print(json)?;
    Ok(())
}

/// The display adapter class lists every installed adapter with its provider,
/// which is more reliable than guessing a driver service name per vendor.
#[cfg(target_os = "windows")]
async fn other_gpu() -> Option<&'static str> {
    let text = stdout_of(Command::new("reg").args([
        "query",
        r"HKLM\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
        "/s",
        "/v",
        "ProviderName",
    ]))
    .await?;
    let providers = provider_names(&text);
    if providers
        .iter()
        .any(|p| p.contains("Advanced Micro Devices"))
    {
        Some("AMD GPU")
    } else if providers.iter().any(|p| p.contains("Intel")) {
        Some("Intel GPU")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
async fn other_gpu() -> Option<&'static str> {
    Path::new("/sys/module/amdgpu")
        .exists()
        .then_some("AMD GPU")
}

#[cfg(target_os = "macos")]
async fn other_gpu() -> Option<&'static str> {
    Some("Apple graphics")
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn provider_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.split_once("REG_SZ"))
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect()
}

/// An AMD-only machine is not a broken install: the CUDA worker packs are
/// optional and every core path runs without them.
async fn gpu(report: &mut Report) {
    if executable(Command::new("nvidia-smi").arg("-L")).await {
        report.check("GPU", true, "NVIDIA driver detected", "");
        return;
    }
    if let Some(vendor) = other_gpu().await {
        report.check(
            "GPU",
            true,
            format!("{vendor} detected (no NVIDIA driver, CUDA worker packs unavailable)"),
            "",
        );
        return;
    }
    let fix = if cfg!(windows) {
        "Start-Process https://www.nvidia.com/drivers/"
    } else if cfg!(target_os = "macos") {
        "deskdive run --text-only"
    } else {
        "xdg-open https://www.nvidia.com/drivers/"
    };
    report.check("GPU", false, "no NVIDIA or AMD driver detected", fix);
}

pub async fn run(
    config: &AppConfig,
    all_routes: bool,
    auth: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    let path = deskdive::config::default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("env");
    let all_routes =
        all_routes || std::env::var("DESKDIVE_DOCTOR_ALL_ROUTES").as_deref() == Ok("1");
    let store = EnvFileStore::new(path);
    if auth {
        let selected = selected_providers(config, all_routes)?;
        let mut report = Report::default();
        for (name, provider) in selected {
            if !matches!(
                provider.profile().adapter.as_str(),
                "gemini-live" | "qwen-omni-realtime" | "openai-realtime"
            ) {
                continue;
            }
            let ok = timeout(
                PROBE_TIMEOUT,
                deskdive::models::routing::authenticate_realtime(&provider, &store),
            )
            .await
            .unwrap_or(false);
            report.check(
                "realtime_auth",
                ok,
                if ok {
                    format!("{name} authenticated")
                } else {
                    format!("{name} handshake failed")
                },
                "Check the realtime model, endpoint and API key",
            );
        }
        if report.0.is_empty() {
            report.check(
                "realtime_auth",
                false,
                "No realtime route selected",
                "Select a realtime provider",
            );
        }
        report.print(json)?;
        return Ok(());
    }
    run_with_options(config, &store, all_routes, json, hud).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    #[test]
    fn wayland_input_monitor_skips_probe_when_disabled_and_reports_readiness() {
        use super::{Report, io, wayland_input_monitor};

        let mut report = Report::default();
        wayland_input_monitor(&mut report, false, || {
            panic!("disabled wayland_monitor must not touch /dev/input")
        });
        let [disabled] = report.0.as_slice() else {
            panic!("expected one check")
        };
        let json = serde_json::to_value(disabled).unwrap();
        assert_eq!(json["name"], "Wayland input monitor");
        assert_eq!(json["ok"], true);
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .contains("wayland_monitor = true")
        );
        assert!(json["fix"].is_null());

        for (count, expected_word) in [
            (1, "1 readable evdev device "),
            (8, "8 readable evdev devices "),
        ] {
            let mut report = Report::default();
            wayland_input_monitor(&mut report, true, || Ok(count));
            let json = serde_json::to_value(&report.0[0]).unwrap();
            assert_eq!(json["ok"], true);
            assert!(json["detail"].as_str().unwrap().contains(expected_word));
            assert!(json["fix"].is_null());
        }

        let mut report = Report::default();
        wayland_input_monitor(&mut report, true, || {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        let json = serde_json::to_value(&report.0[0]).unwrap();
        assert_eq!(json["ok"], false);
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .starts_with("Wayland evdev:")
        );
        assert!(json["fix"].as_str().unwrap().contains("input group"));

        let mut report = Report::default();
        wayland_input_monitor(&mut report, true, || {
            Err(io::Error::other("no verified evdev Escape key"))
        });
        let json = serde_json::to_value(&report.0[0]).unwrap();
        assert_eq!(json["ok"], false);
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .contains("no verified evdev Escape key")
        );
        assert!(
            json["fix"]
                .as_str()
                .unwrap()
                .contains("wayland_monitor = false")
        );
    }

    #[test]
    fn gnome_masked_root_error_avoids_xvfb_suggestion() {
        let masked = desktop_error_fix("GNOME XWayland returned a blank desktop.");
        assert!(!masked.contains("xvfb-run"));
        assert!(masked.contains("--session wayland"));
        assert_eq!(desktop_error_fix("display vanished"), DISPLAY_FIX);
    }

    #[test]
    fn only_a_black_xwayland_frame_fails_the_x11_image_check() {
        let black = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]));
        let mut drawn = black.clone();
        drawn.put_pixel(7, 7, image::Rgba([0, 0, 1, 255]));
        for (xwayland, frame, reported) in [
            (true, &black, true),
            (true, &drawn, false),
            (false, &black, false),
        ] {
            let mut report = Report::default();
            x11_image(&mut report, xwayland, frame);
            assert_eq!(report.0.len(), usize::from(reported));
            if reported {
                let check = serde_json::to_value(&report.0[0]).unwrap();
                assert_eq!(check["name"], "X11 image");
                assert_eq!(check["ok"], false);
                assert!(check["fix"].as_str().unwrap().contains("--session wayland"));
            }
        }
    }

    #[test]
    fn venv_python_matches_the_platform_layout() {
        let expected = if cfg!(windows) {
            "Scripts/python.exe"
        } else {
            "bin/python"
        };
        assert_eq!(
            venv_python("engine/dexter/.venv"),
            Path::new("engine/dexter/.venv").join(expected)
        );
    }

    #[test]
    fn worker_hints_run_from_the_module_directory_and_quote_the_model_dir() {
        let dexter = venv_python(".venv").display().to_string();
        let vlx = venv_python(".venv").display().to_string();

        assert!(dexter_hint().contains(&dexter));
        assert!(vlx_hint().contains(&vlx));
        // Grounder runs from the VLX environment and has no venv of its own.
        assert!(grounder_hint().contains(&venv_python("engine/vlx/.venv").display().to_string()));

        for (hint, module) in [(dexter_hint(), "dexter"), (vlx_hint(), "vlx")] {
            assert!(!hint.contains("&&"));
            assert!(!hint.contains(&format!("engine/{module}/engine/{module}")));
            assert!(!hint.contains("<model dir>"));
            let variable = if cfg!(windows) {
                format!(
                    "$env:{}",
                    if module == "dexter" {
                        "DEXTER_MODEL_DIR"
                    } else {
                        "VLX_MODEL_DIR"
                    }
                )
            } else {
                format!(
                    "${}",
                    if module == "dexter" {
                        "DEXTER_MODEL_DIR"
                    } else {
                        "VLX_MODEL_DIR"
                    }
                )
            };
            assert!(hint.contains(&format!("\"{variable}\"")));
        }
    }

    #[test]
    fn provider_names_reads_only_the_registry_values() {
        let output = r"
HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0000
    ProviderName    REG_SZ    Advanced Micro Devices, Inc.

HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0001
    ProviderName    REG_SZ    Microsoft
";
        assert_eq!(
            provider_names(output),
            ["Advanced Micro Devices, Inc.", "Microsoft"]
        );
    }
}
