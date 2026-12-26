//! Fixed native launchers only. Never pass model text to a command interpreter
//! or let a child inherit the MCP transport.
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use url::Url;

use super::*;

pub(super) fn focused(observation: &Observation, target: &str) -> bool {
    let target = target.trim();
    if target.is_empty() {
        return false;
    }
    let needle = target.to_lowercase();
    observation.active_window.as_ref().is_some_and(|window| {
        window.id.eq_ignore_ascii_case(target)
            || window.title.trim().to_lowercase() == needle
            || window
                .app
                .as_deref()
                .is_some_and(|app| app.trim().to_lowercase() == needle)
    })
}

/// Validate a direct `focus_window` target (window title, app/class name, or
/// window ID). Subprocess fallback paths still enforce stricter CLI argument
/// checks inside [`launcher`].
pub(super) fn validate_focus_target(target: &str) -> Result<(), ControlError> {
    if target.trim().is_empty() || target.contains(|c: char| c.is_control() && c != '\t') {
        return Err(ControlError::InvalidRequest("Invalid native target".into()));
    }
    Ok(())
}

/// Verify that post-activation focus actually landed on the exact resolved
/// window ID, rejecting wrong windows even when their title matches or
/// contains the requested name.
pub(super) fn verify_focused_window_id(observation: &Observation, expected_id: &str) -> Verdict {
    match &observation.active_window {
        Some(window) if window.id.eq_ignore_ascii_case(expected_id) => Verdict::Confirmed {
            reason: "Window focused".into(),
        },
        Some(window) => Verdict::Contradicted {
            reason: format!(
                "Expected window {expected_id} to be focused, but active window is \"{}\" ({})",
                window.title, window.id
            ),
        },
        None => Verdict::Uncertain {
            reason: format!(
                "Expected window {expected_id} to be focused, but active window was unavailable"
            ),
        },
    }
}

/// The folder a spoken or typed name refers to, as a Windows shell location.
/// `Some("")` is File Explorer itself. Names are matched in English and
/// Spanish, without accents or case, because models pass the user's words.
pub(super) fn known_folder(target: &str) -> Option<&'static str> {
    let name: String = target
        .trim()
        .trim_matches(|c: char| c == '"' || c == '\'')
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' => 'u',
            other => other,
        })
        .collect();
    let name = name
        .strip_prefix("carpeta de ")
        .or_else(|| name.strip_prefix("la carpeta de "))
        .or_else(|| name.strip_prefix("mis "))
        .or_else(|| name.strip_prefix("my "))
        .unwrap_or(&name)
        .trim();
    Some(match name {
        "explorer"
        | "explorer.exe"
        | "file explorer"
        | "windows explorer"
        | "explorador"
        | "explorador de archivos"
        | "explorador de windows"
        | "this pc"
        | "este equipo" => "",
        "downloads" | "descargas" => "shell:Downloads",
        "documents" | "documentos" => "shell:Personal",
        "pictures" | "images" | "imagenes" | "fotos" => "shell:My Pictures",
        "desktop" | "escritorio" => "shell:Desktop",
        "music" | "musica" => "shell:My Music",
        "videos" => "shell:My Video",
        _ => return None,
    })
}

/// Turn the friendlier intents a voice model reaches for into the fixed native
/// launches below. The user's words only ever become one URL-encoded argument.
pub(super) fn rewrite(intent: &str, target: &str) -> Option<(&'static str, String)> {
    let query = target.trim();
    let encoded = || url::form_urlencoded::byte_serialize(query.as_bytes()).collect::<String>();
    Some(match intent {
        "launch_app" if browser(query) => ("open_url", "https://www.google.com".into()),
        "search_web" if !query.is_empty() => (
            "open_url",
            format!("https://www.google.com/search?q={}", encoded()),
        ),
        "search_youtube" if !query.is_empty() => (
            "open_url",
            format!("https://www.youtube.com/results?search_query={}", encoded()),
        ),
        "search_spotify" if !query.is_empty() => (
            "open_spotify",
            format!("spotify:search:{}", encoded().replace('+', "%20")),
        ),
        _ => return None,
    })
}

/// Whether an application name means "the web browser" rather than a product.
fn browser(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "browser"
            | "web browser"
            | "default browser"
            | "internet"
            | "navegador"
            | "navegador web"
            | "el navegador"
            | "explorador web"
    )
}

/// Browser product names that may not match a desktop entry exactly. Used only
/// as a fallback so "open Firefox" still opens the default browser when Firefox
/// is not installed.
fn browser_product(name: &str) -> bool {
    let name = name
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_lowercase();
    browser(&name)
        || name.split(|c: char| !c.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "browser"
                    | "navegador"
                    | "firefox"
                    | "mozilla"
                    | "chrome"
                    | "chromium"
                    | "brave"
                    | "edge"
                    | "opera"
                    | "vivaldi"
                    | "safari"
            )
        })
}

#[cfg(target_os = "linux")]
fn linux_app_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(dir).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(home).join(".local/share/applications"));
    }
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    roots.extend(
        dirs.split(':')
            .filter(|dir| !dir.is_empty())
            .map(|dir| PathBuf::from(dir).join("applications")),
    );
    roots
}

#[cfg(target_os = "linux")]
fn app_name_score(name: &str, query: &str) -> Option<(u8, usize)> {
    let name = name
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_lowercase();
    if name.is_empty() {
        return None;
    }
    // Exact, then prefix, then substring; shortest matched name breaks ties.
    let rank = if name == query {
        0
    } else if let Some(rest) = name.strip_prefix(query)
        && (rest.starts_with(' ') || rest.starts_with('(') || rest.starts_with('-'))
    {
        1
    } else if name.starts_with(query)
        || query
            .strip_prefix(&name)
            .is_some_and(|rest| rest.starts_with(' '))
    {
        2
    } else if name.contains(query) {
        3
    } else {
        return None;
    };
    Some((rank, name.len()))
}

#[cfg(target_os = "linux")]
fn consider_app_score(best: &mut Option<(u8, usize)>, value: &str, query: &str, weight: u8) {
    if let Some((rank, len)) = app_name_score(value, query) {
        let score = (rank.saturating_add(weight), len);
        if best.is_none_or(|current| score < current) {
            *best = Some(score);
        }
    }
}

#[cfg(target_os = "linux")]
fn desktop_entry_score(path: &Path, id: &str, query: &str, desktops: &str) -> Option<(u8, usize)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut best = None;
    consider_app_score(&mut best, id, query, 0);
    let mut kind = "";
    let mut hidden = false;
    let mut no_display = false;
    let mut only_show_in = String::new();
    let mut not_show_in = String::new();
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Type" => kind = value,
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "OnlyShowIn" => only_show_in = value.to_owned(),
            "NotShowIn" => not_show_in = value.to_owned(),
            "Name" => consider_app_score(&mut best, value, query, 0),
            "GenericName" => consider_app_score(&mut best, value, query, 3),
            "Keywords" => {
                for keyword in value.split(';') {
                    consider_app_score(&mut best, keyword, query, 1);
                }
            }
            "Exec" => {
                if let Some(program) = value.split_whitespace().next() {
                    let program = Path::new(program.trim_matches('"'));
                    if let Some(name) = program.file_name().and_then(|name| name.to_str()) {
                        consider_app_score(&mut best, name, query, 1);
                    }
                }
            }
            _ if key.starts_with("Name[") => consider_app_score(&mut best, value, query, 0),
            _ if key.starts_with("GenericName[") => consider_app_score(&mut best, value, query, 3),
            _ => {}
        }
    }
    // Entries shown only on other desktops (or hidden on this one) are not
    // launch candidates here, matching XDG_CURRENT_DESKTOP semantics.
    let lists_current = |list: &str| {
        list.split(';')
            .any(|d| !d.is_empty() && desktops.split(':').any(|c| c == d))
    };
    if hidden
        || no_display
        || (!kind.is_empty() && kind != "Application")
        || (!only_show_in.is_empty() && !lists_current(&only_show_in))
        || lists_current(&not_show_in)
    {
        return None;
    }
    best
}

#[cfg(target_os = "linux")]
fn scan_desktop_dir(
    root: &Path,
    dir: &Path,
    query: &str,
    desktops: &str,
    depth: u8,
    seen: &mut HashSet<String>,
    best: &mut Option<(u8, usize, String)>,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // Sorted order so ties are stable across filesystems.
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            scan_desktop_dir(root, &path, query, desktops, depth + 1, seen, best);
            continue;
        }
        if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let id = relative
            .with_extension("")
            .to_string_lossy()
            .replace('/', "-");
        if id.is_empty() || id.starts_with('-') || id.contains(char::is_control) {
            continue;
        }
        // As in XDG lookup, the first directory that defines an id owns it:
        // a user entry (even Hidden=true) shadows the system one.
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some((rank, len)) = desktop_entry_score(&path, &id, query, desktops) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(current, current_len, _)| (rank, len) < (*current, *current_len))
        {
            *best = Some((rank, len, id));
        }
    }
}

#[cfg(target_os = "linux")]
fn find_app_in_roots(roots: &[PathBuf], target: &str, desktops: &str) -> Option<String> {
    let query = target
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_lowercase();
    if query.is_empty() {
        return None;
    }
    let mut seen = HashSet::new();
    let mut best = None;
    for root in roots {
        scan_desktop_dir(root, root, &query, desktops, 0, &mut seen, &mut best);
    }
    best.map(|(_, _, id)| id)
}

#[cfg(target_os = "linux")]
fn linux_app_id(target: &str) -> Option<String> {
    // gtk-launch needs a desktop entry id, not the name users see.
    let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    find_app_in_roots(&linux_app_roots(), target, &desktops)
}

pub(super) async fn launch(intent: &str, target: &str) -> Result<(), ControlError> {
    #[cfg(target_os = "windows")]
    if intent == "launch_app" {
        return crate::desktop::win32::launch_app(target)
            .await
            .map_err(|err| match err {
                DesktopError::InvalidInput(msg) => ControlError::InvalidRequest(msg),
                other => ControlError::from(other),
            });
    }
    let mut command = launcher(intent, target)?;
    // wmctrl only knows X11 windows, so ask Hyprland when it is the compositor.
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    if intent == "focus_window" {
        let name = target.to_owned();
        let focused =
            tokio::task::spawn_blocking(move || crate::desktop::wayland::focus_window(&name))
                .await
                .map_err(|e| DesktopError::Backend(e.to_string()))?;
        if let Some(result) = focused {
            return Ok(result?);
        }
    }
    // explorer.exe reports exit code 1 even when the window opens.
    let checked = command.as_std().get_program() != "explorer.exe";
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|err| DesktopError::Unavailable(err.to_string()))?;
    if checked && !status.success() {
        return Err(DesktopError::Backend(format!("{intent} failed: {status}")).into());
    }
    Ok(())
}

fn launcher(intent: &str, target: &str) -> Result<Command, ControlError> {
    if target.trim().is_empty()
        || target.trim().starts_with('-')
        || target.contains(char::is_control)
    {
        return Err(ControlError::InvalidRequest("Invalid native target".into()));
    }
    if intent == "open_url"
        && !Url::parse(target)
            .is_ok_and(|url| matches!(url.scheme(), "https" | "http") && url.has_host())
    {
        return Err(ControlError::InvalidRequest(
            "Expected an HTTP or HTTPS URL".into(),
        ));
    }
    if intent == "open_spotify" && !target.starts_with("spotify:search:") {
        return Err(ControlError::InvalidRequest(
            "Expected a Spotify search".into(),
        ));
    }
    if intent == "open_folder" && known_folder(target).is_none() {
        return Err(ControlError::InvalidRequest(
            "Unknown folder. Use Downloads, Documents, Pictures, Desktop, Music, Videos or File Explorer"
                .into(),
        ));
    }
    #[cfg(not(target_os = "windows"))]
    if intent == "launch_app" && target.contains(['/', '\\']) {
        return Err(ControlError::InvalidRequest(
            "Expected an application name".into(),
        ));
    }
    #[cfg(target_os = "windows")]
    if intent == "launch_app" {
        crate::desktop::win32_plan::app_target(target)
            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?;
        return Err(ControlError::InvalidRequest(
            "Windows launch_app routes directly through desktop::win32::launch_app".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    let command;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut command;
    #[cfg(target_os = "linux")]
    {
        command = match intent {
            "open_url" | "open_spotify" => {
                let mut open = Command::new("xdg-open");
                open.arg(target);
                open
            }
            "launch_app" => {
                if let Some(id) = linux_app_id(target) {
                    let mut launch = Command::new("gtk-launch");
                    launch.arg(id);
                    launch
                } else if browser_product(target) {
                    let mut open = Command::new("xdg-open");
                    open.arg("https://www.google.com");
                    open
                } else {
                    let mut launch = Command::new("gtk-launch");
                    launch.arg(target);
                    launch
                }
            }
            "focus_window" => {
                let mut focus = Command::new("wmctrl");
                focus.arg("-a");
                focus.arg(target);
                focus
            }
            _ => return Err(ControlError::InvalidRequest("Unknown intent".into())),
        };
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if intent == "open_folder" {
        return Err(
            DesktopError::Unavailable("open_folder is available on Windows only".into()).into(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        command = Command::new("open");
        if intent != "open_url" {
            command.arg("-a");
        }
        command.arg(target);
    }
    #[cfg(target_os = "windows")]
    {
        let folder = match intent {
            "open_folder" | "launch_app" => known_folder(target),
            _ => None,
        };
        if let Some(folder) = folder {
            command = Command::new("explorer.exe");
            if !folder.is_empty() {
                command.arg(folder);
            }
        } else if intent == "open_spotify" {
            command = Command::new("explorer.exe");
            command.arg(target);
        } else if intent == "focus_window" {
            command = Command::new("powershell.exe");
            command.env_remove("PSModulePath");
            command.env("DESKDIVE_FOCUS", target).args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "if (!(New-Object -ComObject WScript.Shell).AppActivate($env:DESKDIVE_FOCUS)) { exit 1 }",
            ]);
        } else {
            command = Command::new("powershell.exe");
            command.env_remove("PSModulePath");
            command.env("DESKDIVE_URL", target).args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "try { Start-Process -FilePath $env:DESKDIVE_URL -ErrorAction Stop; exit 0 } catch { exit 1 }",
            ]);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    return Err(DesktopError::Unavailable(format!("Unsupported intent: {intent}")).into());
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::WindowInfo;
    use image::RgbaImage;
    use tokio::time::Instant;

    fn observation_with_window(window: Option<WindowInfo>) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            },
            frame: Arc::new(RgbaImage::new(64, 48)),
            monitors: Vec::new(),
            active_window: window,
            pointer: None,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_commands_keep_targets_in_one_argument() {
        for (intent, target, program, args) in [
            (
                "open_url",
                "https://example.org/?a=1&b=2",
                "xdg-open",
                vec!["https://example.org/?a=1&b=2"],
            ),
            (
                "launch_app",
                "org.example.Editor",
                "gtk-launch",
                vec!["org.example.Editor"],
            ),
            (
                "focus_window",
                "Draft & Notes",
                "wmctrl",
                vec!["-a", "Draft & Notes"],
            ),
        ] {
            let command = launcher(intent, target).unwrap();
            assert_eq!(command.as_std().get_program(), program);
            assert_eq!(command.as_std().get_args().collect::<Vec<_>>(), args);
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_focus_and_url_use_expected_native_commands() {
        let focus = launcher("focus_window", "Notepad").unwrap();
        assert_eq!(focus.as_std().get_program(), "powershell.exe");
        let url = launcher("open_url", "https://example.org").unwrap();
        let url_cmd = url.as_std();
        assert_eq!(url_cmd.get_program(), "powershell.exe");
        let url_envs: Vec<_> = url_cmd.get_envs().collect();
        assert!(url_envs.contains(&(
            std::ffi::OsStr::new("DESKDIVE_URL"),
            Some(std::ffi::OsStr::new("https://example.org"))
        )));
        assert!(url_envs.contains(&(std::ffi::OsStr::new("PSModulePath"), None)));
        assert!(crate::desktop::win32_plan::app_target(r#""C:\Tools\My App.exe""#).is_ok());
    }

    #[cfg(target_os = "windows")]
    fn windows_open_url_invocation(command: &Command) -> (String, std::ffi::OsString) {
        let std_cmd = command.as_std();
        assert_eq!(std_cmd.get_program(), "powershell.exe");
        let args: Vec<_> = std_cmd.get_args().collect();
        let pos = args
            .iter()
            .position(|arg| *arg == "-Command")
            .expect("missing -Command argument");
        let script = args[pos + 1]
            .to_str()
            .expect("non-UTF-8 PowerShell script")
            .to_owned();
        let envs: Vec<_> = std_cmd.get_envs().collect();
        assert!(envs.contains(&(std::ffi::OsStr::new("PSModulePath"), None)));
        let url = envs
            .iter()
            .find_map(|(k, v)| (*k == std::ffi::OsStr::new("DESKDIVE_URL")).then_some(*v))
            .flatten()
            .expect("missing DESKDIVE_URL environment variable")
            .to_os_string();
        (script, url)
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_open_url_dispatches_and_preserves_query_separators() {
        let target = "https://example.org/search?a=1&b=2";
        let command = launcher("open_url", target).unwrap();
        let (script, env_url) = windows_open_url_invocation(&command);
        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("captured-url.txt");
        let wrapped = format!(
            "function Start-Process {{ \
                [CmdletBinding()] \
                param([Parameter(Mandatory=$true)][string]$FilePath) \
                if ($PSBoundParameters['ErrorAction'] -ne 'Stop') {{ throw 'expected -ErrorAction Stop' }} \
                Set-Content -LiteralPath $env:DESKDIVE_CAPTURE -Value $FilePath -NoNewline \
            }}; \
            {script}"
        );
        let status = std::process::Command::new(command.as_std().get_program())
            .env_remove("PSModulePath")
            .env("DESKDIVE_URL", &env_url)
            .env("DESKDIVE_CAPTURE", &capture)
            .args(["-NoProfile", "-NonInteractive", "-Command", &wrapped])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "expected zero exit code, got {status}");
        assert_eq!(std::fs::read_to_string(&capture).unwrap(), target);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_open_url_propagates_nonzero_exit_on_failure() {
        let target = "https://example.org/fail?a=1&b=2";
        let command = launcher("open_url", target).unwrap();
        let (script, env_url) = windows_open_url_invocation(&command);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("invoked.txt");
        let wrapped = format!(
            "function Start-Process {{ \
                [CmdletBinding()] \
                param([Parameter(Mandatory=$true)][string]$FilePath) \
                if ($PSBoundParameters['ErrorAction'] -ne 'Stop') {{ throw 'expected -ErrorAction Stop' }} \
                Set-Content -LiteralPath $env:DESKDIVE_CAPTURE -Value $FilePath -NoNewline; \
                throw 'simulated Start-Process failure' \
            }}; \
            {script}"
        );
        let status = std::process::Command::new(command.as_std().get_program())
            .env_remove("PSModulePath")
            .env("DESKDIVE_URL", &env_url)
            .env("DESKDIVE_CAPTURE", &marker)
            .args(["-NoProfile", "-NonInteractive", "-Command", &wrapped])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            !status.success(),
            "expected nonzero exit code when Start-Process fails, got {status}"
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), target);
    }

    #[test]
    fn friendly_intents_become_fixed_launches() {
        assert_eq!(
            rewrite("search_youtube", "Bad Bunny & co"),
            Some((
                "open_url",
                "https://www.youtube.com/results?search_query=Bad+Bunny+%26+co".into()
            ))
        );
        assert_eq!(
            rewrite("search_spotify", "La Bamba"),
            Some(("open_spotify", "spotify:search:La%20Bamba".into()))
        );
        assert_eq!(
            rewrite("launch_app", "Navegador"),
            Some(("open_url", "https://www.google.com".into()))
        );
        assert_eq!(rewrite("launch_app", "Spotify"), None);
        assert_eq!(rewrite("search_web", "  "), None);
        assert!(launcher("open_spotify", "spotify:search:x").is_ok());
        assert!(matches!(
            launcher("open_spotify", "spotify:user:x"),
            Err(ControlError::InvalidRequest(_))
        ));
    }

    #[test]
    fn known_folders_match_english_and_spanish_names() {
        for (target, folder) in [
            ("Descargas", Some("shell:Downloads")),
            ("la carpeta de descargas", Some("shell:Downloads")),
            ("Downloads", Some("shell:Downloads")),
            ("Mis Documentos", Some("shell:Personal")),
            ("Imágenes", Some("shell:My Pictures")),
            ("Explorador de archivos", Some("")),
            ("File Explorer", Some("")),
            ("Spotify", None),
        ] {
            assert_eq!(known_folder(target), folder, "{target}");
        }
        assert!(matches!(
            launcher("open_folder", "Spotify"),
            Err(ControlError::InvalidRequest(_))
        ));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_folders_open_in_explorer() {
        let downloads = launcher("open_folder", "Descargas").unwrap();
        assert_eq!(downloads.as_std().get_program(), "explorer.exe");
        assert_eq!(
            downloads.as_std().get_args().collect::<Vec<_>>(),
            ["shell:Downloads"]
        );
        let explorer = launcher("launch_app", "Explorador de archivos").unwrap();
        assert_eq!(explorer.as_std().get_program(), "explorer.exe");
        assert_eq!(explorer.as_std().get_args().count(), 0);
    }

    #[test]
    fn browser_products_fall_back_to_default_browser() {
        for name in [
            "Firefox",
            "Mozilla Firefox",
            "Google Chrome",
            "chromium",
            "Brave",
            "navegador Firefox",
        ] {
            assert!(browser_product(name), "{name}");
        }
        assert!(!browser_product("Spotify"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_launch_app_resolves_desktop_entries_by_name_and_keyword() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("brave-origin-nightly.desktop"),
            "[Desktop Entry]\nType=Application\nName=Brave Origin (nightly)\nGenericName=Web Browser\nKeywords=brave;browser;\nExec=/usr/bin/brave-origin-nightly %U\n",
        )
        .unwrap();
        std::fs::write(
            apps.join("org.example.Editor.desktop"),
            "[Desktop Entry]\nType=Application\nName=Example Editor\nExec=/usr/bin/example-editor\n",
        )
        .unwrap();
        std::fs::write(
            apps.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden App\nHidden=true\nExec=/usr/bin/hidden\n",
        )
        .unwrap();
        let roots = [apps];
        assert_eq!(
            find_app_in_roots(&roots, "Brave", "KDE").as_deref(),
            Some("brave-origin-nightly")
        );
        assert_eq!(
            find_app_in_roots(&roots, "brave origin (nightly)", "KDE").as_deref(),
            Some("brave-origin-nightly")
        );
        assert_eq!(
            find_app_in_roots(&roots, "org.example.Editor", "KDE").as_deref(),
            Some("org.example.Editor")
        );
        assert_eq!(
            find_app_in_roots(&roots, "Example Editor", "KDE").as_deref(),
            Some("org.example.Editor")
        );
        assert_eq!(find_app_in_roots(&roots, "Hidden App", "KDE"), None);
        assert_eq!(find_app_in_roots(&roots, "Firefox", "KDE"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_launch_app_skips_entries_not_shown_on_current_desktop() {
        // Upstream #265 semantics on the local resolver: OnlyShowIn/NotShowIn
        // filtering, substring/prefix ranking, and first-directory shadowing.
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user/applications");
        let system = dir.path().join("system/applications");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        let entry = |name: &str, extra: &str| {
            format!("[Desktop Entry]\nType=Application\nName={name}\n{extra}Exec=/usr/bin/app\n")
        };
        std::fs::write(
            system.join("org.gnome.Calculator.desktop"),
            entry("Calculator", "OnlyShowIn=GNOME;"),
        )
        .unwrap();
        std::fs::write(
            system.join("org.kde.kcalc.desktop"),
            entry("KCalc", "OnlyShowIn=KDE;"),
        )
        .unwrap();
        std::fs::write(
            system.join("notes.desktop"),
            entry("Notes", "NotShowIn=KDE;"),
        )
        .unwrap();
        std::fs::write(system.join("shadowed.desktop"), entry("Shadowed", "")).unwrap();
        std::fs::write(
            user.join("shadowed.desktop"),
            entry("Shadowed", "Hidden=true\n"),
        )
        .unwrap();
        let roots = [user, system];
        // Calculator is GNOME-only, so on KDE the substring/prefix match is KCalc via "calc".
        assert_eq!(
            find_app_in_roots(&roots, "calc", "KDE").as_deref(),
            Some("org.kde.kcalc")
        );
        assert_eq!(
            find_app_in_roots(&roots, "Calculator", "GNOME").as_deref(),
            Some("org.gnome.Calculator")
        );
        assert_eq!(find_app_in_roots(&roots, "Notes", "KDE"), None);
        assert_eq!(
            find_app_in_roots(&roots, "Notes", "GNOME").as_deref(),
            Some("notes")
        );
        // The hidden user entry owns the id and removes the system one.
        assert_eq!(find_app_in_roots(&roots, "Shadowed", "KDE"), None);
    }

    #[test]
    fn invalid_targets_are_rejected_before_creating_a_native_command() {
        for (intent, target) in [
            ("open_url", "file:///tmp/document"),
            ("open_url", "text without a scheme"),
            ("launch_app", "/tmp/program"),
            ("launch_app", "-h"),
            ("launch_app", " -h"),
            ("focus_window", "  "),
            ("focus_window", "foo\nbar"),
        ] {
            assert!(matches!(
                launcher(intent, target),
                Err(ControlError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn verify_focused_window_id_rejects_wrong_instance_even_with_matching_title() {
        let exact = observation_with_window(Some(WindowInfo {
            id: "0x200".into(),
            title: "Editor".into(),
            app: Some("editor.exe".into()),
            editable: None,
            bounds: None,
        }));
        assert!(matches!(
            verify_focused_window_id(&exact, "0x200"),
            Verdict::Confirmed { .. }
        ));

        let same_title_other_id = observation_with_window(Some(WindowInfo {
            id: "0x100".into(),
            title: "Editor".into(),
            app: Some("editor.exe".into()),
            editable: None,
            bounds: None,
        }));
        assert!(matches!(
            verify_focused_window_id(&same_title_other_id, "0x200"),
            Verdict::Contradicted { .. }
        ));

        let substring_title_other_id = observation_with_window(Some(WindowInfo {
            id: "0x101".into(),
            title: "Editor tips".into(),
            app: Some("chrome.exe".into()),
            editable: None,
            bounds: None,
        }));
        assert!(matches!(
            verify_focused_window_id(&substring_title_other_id, "0x200"),
            Verdict::Contradicted { .. }
        ));

        let missing = observation_with_window(None);
        assert!(matches!(
            verify_focused_window_id(&missing, "0x200"),
            Verdict::Uncertain { .. }
        ));
    }

    #[test]
    fn validate_focus_target_allows_tabbed_titles_while_launcher_stays_strict() {
        assert!(validate_focus_target("Ubuntu   24.04\t[Running]").is_ok());
        assert!(validate_focus_target("- Notes").is_ok());
        for bad in ["  ", "foo\nbar", "foo\rbar", "foo\0bar"] {
            assert!(matches!(
                validate_focus_target(bad),
                Err(ControlError::InvalidRequest(_))
            ));
        }
        assert!(matches!(
            launcher("focus_window", "Ubuntu   24.04\t[Running]"),
            Err(ControlError::InvalidRequest(_))
        ));
    }
}
