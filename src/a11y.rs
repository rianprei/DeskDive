//! Semantic desktop observation and action over AT-SPI2 (fase 1 computer use).
//!
//! Muse decides step by step; this module is the eye/hand that reports the
//! accessibility tree and performs toolkit actions (`Action.DoAction`)
//! without coordinates. Set-of-marks numbers visible elements (AT-SPI +
//! OCR + template) over a screenshot so the caller picks a number and the
//! coordinate comes from the measured box, never from guessing pixels.
//!
//! Design notes learned from agent-sh/computer-use-linux (MIT, Avi Fenesh):
//! bounded snapshots with explicit truncation, ambiguity is an error (never
//! guess), revalidate actions right before DoAction, and never replay an
//! action whose outcome is ambiguous. Implemented here directly on zbus;
//! no code copied.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use zbus::Connection;
use zbus::{OwnedObjectPath, OwnedVariant as OwnedValue};

pub type A11yResult<T> = Result<T, String>;

const CALL_TIMEOUT: Duration = Duration::from_millis(900);
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// Browsers expose page content through AT-SPI; never walk them unless the
/// caller names the app explicitly.
const BROWSER_APPS: &[&str] = &["brave", "chromium", "chrome", "firefox"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }
    fn sane(&self) -> bool {
        self.width > 0 && self.height > 0 && self.width <= 16384 && self.height <= 16384
    }
    fn overlaps(&self, other: &Bounds) -> bool {
        let ix = (self.x + self.width).min(other.x + other.width) - self.x.max(other.x);
        let iy = (self.y + self.height).min(other.y + other.height) - self.y.max(other.y);
        if ix <= 0 || iy <= 0 {
            return false;
        }
        let inter = i64::from(ix) * i64::from(iy);
        let smaller = (i64::from(self.width) * i64::from(self.height))
            .min(i64::from(other.width) * i64::from(other.height));
        smaller > 0 && inter * 2 >= smaller
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Element {
    pub app: String,
    pub role: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Bounds>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    pub reference: String,
}

#[derive(Clone, Debug, Default)]
pub struct WalkOptions {
    pub app: Option<String>,
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl WalkOptions {
    pub fn bounded() -> Self {
        Self {
            app: None,
            max_depth: 14,
            max_nodes: 4000,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub elements: Vec<Element>,
    pub visited: usize,
    pub truncated: bool,
    pub elapsed_ms: u128,
    pub apps: Vec<String>,
}

async fn call<T>(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> A11yResult<T>
where
    T: serde::de::DeserializeOwned + zbus::zvariant::Type,
{
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(Some(dest), path, Some(iface), method, body),
    )
    .await
    .map_err(|_| format!("{method} timed out"))?
    .map_err(|e| format!("{method}: {e}"))?;
    reply
        .body()
        .deserialize::<T>()
        .map_err(|e| format!("{method} reply: {e}"))
}

async fn property(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    name: &str,
) -> Option<OwnedValue> {
    let (value,): (OwnedValue,) = call(conn, dest, path, PROPERTIES, "Get", &(iface, name))
        .await
        .ok()?;
    Some(value)
}

async fn string_property(conn: &Connection, dest: &str, path: &str, name: &str) -> String {
    match property(conn, dest, path, ACCESSIBLE, name).await {
        Some(v) => String::try_from(v).unwrap_or_default(),
        None => String::new(),
    }
}

pub async fn connect() -> A11yResult<Connection> {
    let session = Connection::session()
        .await
        .map_err(|e| format!("session bus: {e}"))?;
    let (address,): (String,) = call(
        &session,
        "org.a11y.Bus",
        "/org/a11y/bus",
        "org.a11y.Bus",
        "GetAddress",
        &(),
    )
    .await
    .map_err(|e| format!("AT-SPI bus address (is at-spi2-core running?): {e}"))?;
    zbus::connection::Builder::address(address.as_str())
        .build()
        .await
        .map_err(|e| format!("a11y connect: {e}"))
}

async fn children(conn: &Connection, dest: &str, path: &str) -> Vec<(String, String)> {
    let result: A11yResult<(Vec<(String, OwnedObjectPath)>,)> =
        call(conn, dest, path, ACCESSIBLE, "GetChildren", &()).await;
    match result {
        Ok((kids,)) => kids
            .into_iter()
            .map(|(d, p)| (d, p.as_str().to_owned()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn state_names(words: &[u32]) -> Vec<String> {
    const NAMES: &[(u32, &str)] = &[
        (1, "active"),
        (2, "armed"),
        (3, "busy"),
        (4, "checked"),
        (6, "defunct"),
        (7, "editable"),
        (8, "enabled"),
        (10, "expanded"),
        (11, "focusable"),
        (12, "focused"),
        (15, "iconified"),
        (16, "modal"),
        (20, "pressed"),
        (23, "selected"),
        (24, "sensitive"),
        (25, "showing"),
        (30, "visible"),
        (41, "checkable"),
        (42, "has-popup"),
    ];
    let mut out = Vec::new();
    for (bit, name) in NAMES {
        let word = words.get((bit / 32) as usize).copied().unwrap_or(0);
        if word & (1u32 << (bit % 32)) != 0 {
            out.push((*name).to_owned());
        }
    }
    out
}

async fn describe(
    conn: &Connection,
    app: &str,
    dest: &str,
    path: &str,
    depth: usize,
) -> Option<Element> {
    let name = string_property(conn, dest, path, "Name").await;
    let (role,): (String,) = call(conn, dest, path, ACCESSIBLE, "GetRoleName", &())
        .await
        .unwrap_or_default();
    let description = if name.is_empty() {
        String::new()
    } else {
        string_property(conn, dest, path, "Description").await
    };
    let mut bounds = None;
    let mut actions = Vec::new();
    let mut states = Vec::new();
    if !name.is_empty() || depth <= 1 {
        if let Ok(((x, y, w, h),)) =
            call::<((i32, i32, i32, i32),)>(conn, dest, path, COMPONENT, "GetExtents", &(0u32,))
                .await
        {
            let b = Bounds {
                x,
                y,
                width: w,
                height: h,
            };
            if b.sane() {
                bounds = Some(b);
            }
        }
        if let Ok((list,)) =
            call::<(Vec<(String, String, String)>,)>(conn, dest, path, ACTION, "GetActions", &())
                .await
        {
            actions = list.into_iter().map(|(n, _, _)| n).collect();
        }
        if let Ok((words,)) =
            call::<(Vec<u32>,)>(conn, dest, path, ACCESSIBLE, "GetState", &()).await
        {
            states = state_names(&words);
        }
    }
    Some(Element {
        app: app.to_owned(),
        role,
        name,
        description,
        depth,
        bounds,
        actions,
        states,
        reference: format!("{dest}|{path}"),
    })
}

fn is_browser(app: &str) -> bool {
    let lower = app.to_lowercase();
    BROWSER_APPS.iter().any(|b| lower.contains(b))
}

pub async fn snapshot(conn: &Connection, opts: &WalkOptions) -> A11yResult<Snapshot> {
    let started = Instant::now();
    let roots = children(conn, REGISTRY, ROOT).await;
    if roots.is_empty() {
        return Err("AT-SPI registry has no applications (accessibility off?)".into());
    }
    let mut apps = Vec::new();
    let mut elements = Vec::new();
    let mut visited = 0usize;
    let mut truncated = false;
    for (dest, path) in roots {
        let app = string_property(conn, &dest, &path, "Name").await;
        if let Some(filter) = &opts.app {
            if !app.to_lowercase().contains(&filter.to_lowercase()) {
                continue;
            }
        } else if is_browser(&app) {
            continue;
        }
        apps.push(app.clone());
        let mut stack: Vec<(String, String, usize)> = vec![(dest, path, 0)];
        while let Some((d, p, depth)) = stack.pop() {
            if visited >= opts.max_nodes {
                truncated = true;
                break;
            }
            visited += 1;
            if let Some(el) = describe(conn, &app, &d, &p, depth).await
                && (!el.name.is_empty() || !el.actions.is_empty() || depth == 0)
            {
                elements.push(el);
            }
            if depth < opts.max_depth {
                let kids = children(conn, &d, &p).await;
                for (kd, kp) in kids.into_iter().rev() {
                    stack.push((kd, kp, depth + 1));
                }
            }
        }
        if truncated {
            break;
        }
    }
    Ok(Snapshot {
        elements,
        visited,
        truncated,
        elapsed_ms: started.elapsed().as_millis(),
        apps,
    })
}

pub fn matches(el: &Element, query: &str, role: Option<&str>) -> bool {
    if let Some(r) = role
        && !el.role.eq_ignore_ascii_case(r)
    {
        return false;
    }
    let q = query.to_lowercase();
    el.name.to_lowercase().contains(&q)
        || el.role.to_lowercase().contains(&q)
        || el.app.to_lowercase().contains(&q)
}

pub fn find<'a>(snap: &'a Snapshot, query: &str, role: Option<&str>) -> Vec<&'a Element> {
    snap.elements
        .iter()
        .filter(|el| matches(el, query, role))
        .collect()
}

/// Ambiguity is an error unless the caller gave an explicit index.
pub fn pick<'a>(
    found: &[&'a Element],
    index: Option<usize>,
    query: &str,
) -> A11yResult<&'a Element> {
    if found.is_empty() {
        return Err(format!("no element matches {query:?}"));
    }
    if let Some(i) = index {
        return found
            .get(i)
            .copied()
            .ok_or_else(|| format!("index {i} out of {} matches", found.len()));
    }
    let actionable: Vec<&&Element> = found.iter().filter(|e| !e.actions.is_empty()).collect();
    let pool: Vec<&&Element> = if actionable.is_empty() {
        found.iter().collect()
    } else {
        actionable
    };
    let showing: Vec<&&Element> = pool
        .iter()
        .filter(|e| e.states.iter().any(|s| s == "showing"))
        .copied()
        .collect();
    let pool = if showing.is_empty() { pool } else { showing };
    if pool.len() == 1 {
        return Ok(pool[0]);
    }
    let exact: Vec<&&Element> = pool
        .iter()
        .filter(|e| e.name.eq_ignore_ascii_case(query))
        .copied()
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    let listing: Vec<String> = pool
        .iter()
        .take(8)
        .enumerate()
        .map(|(i, e)| {
            format!(
                "[{i}] {} {:?} in {} actions={:?}",
                e.role, e.name, e.app, e.actions
            )
        })
        .collect();
    Err(format!(
        "ambiguous: {} matches for {query:?}; pass --index:\n{}",
        pool.len(),
        listing.join("\n")
    ))
}

#[derive(Debug, Serialize)]
pub struct ActReport {
    pub app: String,
    pub role: String,
    pub name: String,
    pub action: String,
    pub action_index: i32,
    pub accepted: bool,
    pub dry_run: bool,
    pub elapsed_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Bounds>,
}

/// Toolkit action by name (default first Press/Click-like, never Set Focus
/// unless asked). Revalidates actions right before DoAction; no replay.
pub async fn act(
    conn: &Connection,
    el: &Element,
    action_name: Option<&str>,
    dry_run: bool,
) -> A11yResult<ActReport> {
    let started = Instant::now();
    let (dest, path) = el
        .reference
        .split_once('|')
        .ok_or("element reference is malformed")?;
    let (list,): (Vec<(String, String, String)>,) =
        call(conn, dest, path, ACTION, "GetActions", &()).await?;
    if list.is_empty() {
        return Err(format!("{} {:?} exposes no actions", el.role, el.name));
    }
    let wanted = action_name.map(str::to_lowercase);
    let index = list
        .iter()
        .position(|(n, _, _)| match &wanted {
            Some(w) => n.to_lowercase() == *w,
            None => {
                let n = n.to_lowercase();
                n.contains("press")
                    || n.contains("click")
                    || n.contains("toggle")
                    || n == "activate"
            }
        })
        .or(if wanted.is_none() { Some(0) } else { None })
        .ok_or_else(|| {
            format!(
                "action {:?} not in {:?}",
                action_name.unwrap_or_default(),
                list.iter().map(|a| &a.0).collect::<Vec<_>>()
            )
        })?;
    let accepted = if dry_run {
        false
    } else {
        let (ok,): (bool,) = call(conn, dest, path, ACTION, "DoAction", &(index as i32,)).await?;
        ok
    };
    Ok(ActReport {
        app: el.app.clone(),
        role: el.role.clone(),
        name: el.name.clone(),
        action: list[index].0.clone(),
        action_index: index as i32,
        accepted,
        dry_run,
        elapsed_ms: started.elapsed().as_millis(),
        bounds: el.bounds,
    })
}

// ---------- KWin window geometry (scripting, read-only) ----------

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct WindowGeom {
    pub id: String,
    pub title: String,
    pub app: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub active: bool,
    pub minimized: bool,
}

pub async fn kwin_windows() -> A11yResult<Vec<WindowGeom>> {
    use futures::StreamExt;
    let bus = Connection::session()
        .await
        .map_err(|e| format!("session bus: {e}"))?;
    let client = bus.unique_name().ok_or("no bus name")?.to_string();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let plugin = format!("deskdive-a11y-{token}");
    let dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR unset")?;
    let script_path = PathBuf::from(dir).join(format!("{plugin}.js"));
    let source = format!(
        "const wins = workspace.windowList().map(w => ({{id: String(w.internalId), title: String(w.caption), app: String(w.resourceClass), x: w.frameGeometry.x, y: w.frameGeometry.y, width: w.frameGeometry.width, height: w.frameGeometry.height, active: !!w.active, minimized: !!w.minimized}}));\ncallDBus(\"{client}\", \"/\", \"org.deskdive.A11y\", \"Report\", \"{token}\", JSON.stringify(wins));\n"
    );
    std::fs::write(&script_path, source).map_err(|e| e.to_string())?;
    let result = async {
        let mut messages = zbus::MessageStream::from(&bus);
        let loaded = bus
            .call_method(
                Some("org.kde.KWin"),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "loadScript",
                &(script_path.to_str().ok_or("bad path")?, plugin.as_str()),
            )
            .await
            .map_err(|e| e.to_string())?;
        let kwin_sender = loaded.header().sender().map(|s| s.to_string());
        let id: i32 = loaded.body().deserialize().map_err(|e| e.to_string())?;
        bus.call_method(
            Some("org.kde.KWin"),
            format!("/Scripting/Script{id}").as_str(),
            Some("org.kde.kwin.Script"),
            "run",
            &(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let next = tokio::time::timeout_at(deadline, messages.next())
                .await
                .map_err(|_| "KWin scripting: no answer in 2s".to_owned())?;
            let message = next
                .ok_or("session bus closed")?
                .map_err(|e| e.to_string())?;
            let header = message.header();
            if header
                .interface()
                .is_none_or(|i| i.as_str() != "org.deskdive.A11y")
                || header.sender().map(|s| s.to_string()) != kwin_sender
            {
                continue;
            }
            let (answered, payload): (String, String) =
                message.body().deserialize().map_err(|e| e.to_string())?;
            if answered == token {
                return serde_json::from_str::<Vec<WindowGeom>>(&payload)
                    .map_err(|e| e.to_string());
            }
        }
    }
    .await;
    let _ = bus
        .call_method(
            Some("org.kde.KWin"),
            "/Scripting",
            Some("org.kde.kwin.Scripting"),
            "unloadScript",
            &(plugin.as_str(),),
        )
        .await;
    let _ = std::fs::remove_file(&script_path);
    result
}

// ---------- Set-of-marks ----------

#[derive(Clone, Debug, Serialize)]
pub struct Mark {
    pub mark: usize,
    pub source: String,
    pub label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub app: String,
    pub bounds: Bounds,
    pub center: (i32, i32),
    pub point: (f64, f64),
}

fn make_mark(
    mark: usize,
    source: &str,
    label: &str,
    role: &str,
    app: &str,
    bounds: Bounds,
    image_size: (u32, u32),
) -> Mark {
    let center = bounds.center();
    let point = (
        f64::from(center.0) / f64::from(image_size.0.max(1)),
        f64::from(center.1) / f64::from(image_size.1.max(1)),
    );
    Mark {
        mark,
        source: source.to_owned(),
        label: label.to_owned(),
        role: role.to_owned(),
        app: app.to_owned(),
        bounds,
        center,
        point,
    }
}

pub fn marks_from_snapshot(snap: &Snapshot, image_size: (u32, u32), limit: usize) -> Vec<Mark> {
    let mut seen: HashSet<(String, i32, i32, i32, i32)> = HashSet::new();
    let mut raw: Vec<&Element> = snap
        .elements
        .iter()
        .filter(|e| {
            e.bounds.is_some()
                && (!e.name.is_empty() || !e.actions.is_empty())
                && e.role != "frame"
                && e.role != "application"
                && e.states.iter().any(|s| s == "showing")
                && !e.states.iter().any(|s| s == "defunct")
        })
        .collect();
    raw.sort_by_key(|e| {
        (
            e.bounds.map(|b| b.y).unwrap_or(0),
            e.bounds.map(|b| b.x).unwrap_or(0),
            e.depth,
        )
    });
    let mut marks = Vec::new();
    for el in raw {
        let b = el.bounds.unwrap();
        if b.x + b.width <= 0
            || b.y + b.height <= 0
            || b.x >= image_size.0 as i32
            || b.y >= image_size.1 as i32
        {
            continue;
        }
        if !seen.insert((el.name.clone(), b.x, b.y, b.width, b.height)) {
            continue;
        }
        if marks.len() >= limit {
            break;
        }
        marks.push(make_mark(
            marks.len() + 1,
            "atspi",
            &el.name,
            &el.role,
            &el.app,
            b,
            image_size,
        ));
    }
    marks
}

/// OCR words via tesseract TSV, merged where AT-SPI has no box.
pub fn ocr_marks(
    image: &Path,
    existing: &[Mark],
    image_size: (u32, u32),
    limit: usize,
) -> Vec<Mark> {
    let output = std::process::Command::new("tesseract")
        .arg(image)
        .args(["stdout", "--psm", "11", "tsv"])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut marks = Vec::new();
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 || cols[0] != "5" {
            continue;
        }
        let (Ok(x), Ok(y), Ok(w), Ok(h), Ok(conf)) = (
            cols[6].parse::<i32>(),
            cols[7].parse::<i32>(),
            cols[8].parse::<i32>(),
            cols[9].parse::<i32>(),
            cols[10].parse::<f64>(),
        ) else {
            continue;
        };
        let word = cols[11].trim();
        if word.is_empty() || conf < 40.0 || w <= 0 || h <= 0 {
            continue;
        }
        let bounds = Bounds {
            x,
            y,
            width: w,
            height: h,
        };
        if existing
            .iter()
            .chain(marks.iter())
            .any(|m| m.bounds.overlaps(&bounds))
        {
            continue;
        }
        if marks.len() >= limit {
            break;
        }
        marks.push(make_mark(
            existing.len() + marks.len() + 1,
            "ocr",
            word,
            "",
            "",
            bounds,
            image_size,
        ));
    }
    marks
}

/// Mean-subtracted correlation of needle at (ox, oy) in hay.
fn corr(
    hay: &image::GrayImage,
    needle: &image::GrayImage,
    ox: i32,
    oy: i32,
    nmean: f64,
    nvar: f64,
) -> f64 {
    let (nw, nh) = (needle.width() as i32, needle.height() as i32);
    let mut sum = 0.0;
    for y in 0..nh {
        for x in 0..nw {
            sum += f64::from(hay.get_pixel((ox + x) as u32, (oy + y) as u32)[0]);
        }
    }
    let hmean = sum / f64::from(nw * nh);
    let (mut num, mut hvar) = (0.0, 0.0);
    for y in 0..nh {
        for x in 0..nw {
            let hv = f64::from(hay.get_pixel((ox + x) as u32, (oy + y) as u32)[0]) - hmean;
            let nv = f64::from(needle.get_pixel(x as u32, y as u32)[0]) - nmean;
            num += hv * nv;
            hvar += hv * hv;
        }
    }
    if hvar <= 0.0 {
        0.0
    } else {
        num / (hvar.sqrt() * nvar.sqrt())
    }
}

fn mean_var(img: &image::GrayImage) -> (f64, f64) {
    let n = f64::from(img.width() * img.height());
    let mean = img.pixels().map(|p| f64::from(p[0])).sum::<f64>() / n;
    let var = img.pixels().map(|p| (f64::from(p[0]) - mean).powi(2)).sum();
    (mean, var)
}

/// Bounded template match. A coarse stride grid collapses correlation for
/// text templates (2 px offset -> ~0.15), so the coarse pass runs on a
/// downscaled pair (blur makes the peak survive) and full resolution
/// refines around the top candidates.
pub fn template_mark(
    image: &Path,
    template: &Path,
    mark: usize,
    image_size: (u32, u32),
    threshold: f64,
) -> Option<Mark> {
    let hay = image::open(image).ok()?.to_luma8();
    let needle = image::open(template).ok()?.to_luma8();
    let (hw, hh) = (hay.width() as i32, hay.height() as i32);
    let (nw, nh) = (needle.width() as i32, needle.height() as i32);
    if nw == 0 || nh == 0 || nw > hw || nh > hh || nw > 400 || nh > 400 {
        return None;
    }
    let (nmean, nvar) = mean_var(&needle);
    if nvar <= 0.0 {
        return None;
    }
    let factor: u32 = if nw >= 32 && nh >= 16 {
        4
    } else if nw >= 16 && nh >= 8 {
        2
    } else {
        1
    };
    let mut candidates: Vec<(i32, i32)> = Vec::new();
    if factor == 1 {
        candidates.push((0, 0));
    } else {
        let small_hay = image::imageops::resize(
            &hay,
            hay.width() / factor,
            hay.height() / factor,
            image::imageops::FilterType::Triangle,
        );
        let small_needle = image::imageops::resize(
            &needle,
            (needle.width() / factor).max(1),
            (needle.height() / factor).max(1),
            image::imageops::FilterType::Triangle,
        );
        let (smean, svar) = mean_var(&small_needle);
        if svar <= 0.0 {
            return None;
        }
        let (sw, sh) = (small_hay.width() as i32, small_hay.height() as i32);
        let (snw, snh) = (small_needle.width() as i32, small_needle.height() as i32);
        let mut coarse: Vec<(f64, i32, i32)> = Vec::new();
        for y in 0..=(sh - snh) {
            for x in 0..=(sw - snw) {
                coarse.push((corr(&small_hay, &small_needle, x, y, smean, svar), x, y));
            }
        }
        coarse.sort_by(|a, b| b.0.total_cmp(&a.0));
        coarse.truncate(64);
        candidates = coarse
            .into_iter()
            .map(|(_, x, y)| (x * factor as i32, y * factor as i32))
            .collect();
    }
    let reach = if factor == 1 {
        (hw - nw).max(hh - nh)
    } else {
        factor as i32 + 2
    };
    let (mut best, mut bx, mut by) = (f64::MIN, 0, 0);
    for (cx, cy) in candidates {
        for y in (cy - reach).max(0)..=(cy + reach).min(hh - nh) {
            for x in (cx - reach).max(0)..=(cx + reach).min(hw - nw) {
                let s = corr(&hay, &needle, x, y, nmean, nvar);
                if s > best {
                    (best, bx, by) = (s, x, y);
                }
            }
        }
    }
    if best < threshold {
        return None;
    }
    Some(make_mark(
        mark,
        "template",
        &format!("template score={best:.3}"),
        "",
        "",
        Bounds {
            x: bx,
            y: by,
            width: nw,
            height: nh,
        },
        image_size,
    ))
}

const DIGITS: [[&str; 5]; 10] = [
    ["111", "101", "101", "101", "111"],
    ["010", "110", "010", "010", "111"],
    ["111", "001", "111", "100", "111"],
    ["111", "001", "111", "001", "111"],
    ["101", "101", "111", "001", "001"],
    ["111", "100", "111", "001", "111"],
    ["111", "100", "111", "101", "111"],
    ["111", "001", "010", "010", "010"],
    ["111", "101", "111", "101", "111"],
    ["111", "101", "111", "001", "111"],
];

/// Draw numbered boxes over a screenshot copy.
pub fn annotate(image: &Path, marks: &[Mark], out: &Path) -> A11yResult<PathBuf> {
    let mut img = image::open(image)
        .map_err(|e| format!("open {}: {e}", image.display()))?
        .to_rgba8();
    let (w, h) = (img.width() as i32, img.height() as i32);
    let red = image::Rgba([255, 40, 40, 255]);
    let white = image::Rgba([255, 255, 255, 255]);
    let put = |img: &mut image::RgbaImage, x: i32, y: i32, c: image::Rgba<u8>| {
        if x >= 0 && y >= 0 && x < w && y < h {
            img.put_pixel(x as u32, y as u32, c);
        }
    };
    for m in marks {
        let b = m.bounds;
        for t in 0..2 {
            for x in b.x..b.x + b.width {
                put(&mut img, x, b.y + t, red);
                put(&mut img, x, b.y + b.height - 1 - t, red);
            }
            for y in b.y..b.y + b.height {
                put(&mut img, b.x + t, y, red);
                put(&mut img, b.x + b.width - 1 - t, y, red);
            }
        }
        let label = m.mark.to_string();
        let lw = (label.len() as i32) * 8 + 4;
        let lh = 14;
        let lx = b.x.clamp(0, (w - lw).max(0));
        let ly = (b.y - lh).clamp(0, (h - lh).max(0));
        for y in ly..ly + lh {
            for x in lx..lx + lw {
                put(&mut img, x, y, red);
            }
        }
        for (i, ch) in label.chars().enumerate() {
            let d = ch.to_digit(10).unwrap_or(0) as usize;
            for (row, bits) in DIGITS[d].iter().enumerate() {
                for (col, bit) in bits.chars().enumerate() {
                    if bit == '1' {
                        for dy in 0..2 {
                            for dx in 0..2 {
                                put(
                                    &mut img,
                                    lx + 2 + i as i32 * 8 + col as i32 * 2 + dx,
                                    ly + 2 + row as i32 * 2 + dy,
                                    white,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    img.save(out)
        .map_err(|e| format!("save {}: {e}", out.display()))?;
    Ok(out.to_path_buf())
}

/// Silent screenshot via spectacle (KDE).
pub fn capture_screenshot(out: &Path) -> A11yResult<(u32, u32)> {
    let status = std::process::Command::new("spectacle")
        .args(["-b", "-n", "-o"])
        .arg(out)
        .status()
        .map_err(|e| format!("spectacle: {e}"))?;
    if !status.success() {
        return Err(format!("spectacle exited {status}"));
    }
    let img = image::open(out).map_err(|e| format!("screenshot read: {e}"))?;
    Ok((img.width(), img.height()))
}

// ---------- CLI dispatch ----------

use crate::cli::A11yCommand;

pub async fn run(command: A11yCommand, _json: bool) -> A11yResult<serde_json::Value> {
    match command {
        A11yCommand::Windows => {
            let windows = kwin_windows().await?;
            Ok(serde_json::json!({"windows": windows}))
        }
        A11yCommand::Apps => {
            let conn = connect().await?;
            let roots = children(&conn, REGISTRY, ROOT).await;
            let mut apps = Vec::new();
            for (dest, path) in roots {
                apps.push(string_property(&conn, &dest, &path, "Name").await);
            }
            Ok(serde_json::json!({"apps": apps}))
        }
        A11yCommand::Tree {
            app,
            max_depth,
            limit,
        } => {
            let conn = connect().await?;
            let snap = snapshot(
                &conn,
                &WalkOptions {
                    app,
                    max_depth,
                    max_nodes: limit,
                },
            )
            .await?;
            Ok(serde_json::to_value(&snap).map_err(|e| e.to_string())?)
        }
        A11yCommand::Find {
            query,
            app,
            role,
            limit,
        } => {
            let conn = connect().await?;
            let opts = WalkOptions {
                app,
                ..WalkOptions::bounded()
            };
            let snap = snapshot(&conn, &opts).await?;
            let found = find(&snap, &query, role.as_deref());
            let total = found.len();
            let shown: Vec<&Element> = found.into_iter().take(limit).collect();
            Ok(serde_json::json!({
                "query": query, "matches": total, "shown": shown.len(),
                "visited": snap.visited, "truncated": snap.truncated,
                "elapsed_ms": snap.elapsed_ms, "elements": shown,
            }))
        }
        A11yCommand::Act {
            query,
            app,
            role,
            action,
            index,
            dry_run,
        } => {
            let conn = connect().await?;
            let opts = WalkOptions {
                app,
                ..WalkOptions::bounded()
            };
            let snap = snapshot(&conn, &opts).await?;
            let found = find(&snap, &query, role.as_deref());
            let el = pick(&found, index, &query)?.clone();
            let report = act(&conn, &el, action.as_deref(), dry_run).await?;
            Ok(serde_json::to_value(&report).map_err(|e| e.to_string())?)
        }
        A11yCommand::Marks {
            app,
            image,
            out,
            ocr,
            template,
            limit,
        } => {
            let started = Instant::now();
            let (image_path, size) = match &image {
                Some(path) => {
                    let img = image::open(path).map_err(|e| format!("image: {e}"))?;
                    (path.clone(), (img.width(), img.height()))
                }
                None => {
                    let path = std::env::temp_dir()
                        .join(format!("deskdive-marks-{}.png", std::process::id()));
                    let size = capture_screenshot(&path)?;
                    (path, size)
                }
            };
            let conn = connect().await?;
            let opts = WalkOptions {
                app,
                ..WalkOptions::bounded()
            };
            let snap = snapshot(&conn, &opts).await?;
            let atspi_limit = if ocr { limit * 2 / 3 } else { limit };
            let mut marks = marks_from_snapshot(&snap, size, atspi_limit);
            if ocr {
                let extra = ocr_marks(&image_path, &marks, size, limit.saturating_sub(marks.len()));
                marks.extend(extra);
            }
            if let Some(template) = &template
                && let Some(mark) =
                    template_mark(&image_path, template, marks.len() + 1, size, 0.85)
            {
                marks.push(mark);
            }
            let annotated = match &out {
                Some(out) => Some(annotate(&image_path, &marks, out)?.display().to_string()),
                None => None,
            };
            Ok(serde_json::json!({
                "image": image_path.display().to_string(),
                "annotated": annotated,
                "image_size": size,
                "marks": marks,
                "visited": snap.visited,
                "truncated": snap.truncated,
                "elapsed_ms": started.elapsed().as_millis(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(name: &str, role: &str, actions: &[&str], states: &[&str]) -> Element {
        Element {
            app: "plasmashell".into(),
            role: role.into(),
            name: name.into(),
            description: String::new(),
            depth: 2,
            bounds: Some(Bounds {
                x: 10,
                y: 10,
                width: 50,
                height: 20,
            }),
            actions: actions.iter().map(|s| s.to_string()).collect(),
            states: states.iter().map(|s| s.to_string()).collect(),
            reference: ":1.6|/org/a11y/atspi/accessible/1".into(),
        }
    }

    #[test]
    fn pick_refuses_ambiguity_and_accepts_index() {
        let a = el("Volume", "push button", &["Press"], &["showing"]);
        let b = el("Volume", "push button", &["Press"], &["showing"]);
        let found = vec![&a, &b];
        assert!(pick(&found, None, "Volume").is_err());
        assert!(pick(&found, Some(1), "Volume").is_ok());
    }

    #[test]
    fn pick_prefers_showing_actionable() {
        let hidden = el("Relogio", "push button", &["Press"], &[]);
        let shown = el(
            "Relogio digital",
            "push button",
            &["Press"],
            &["showing", "visible"],
        );
        let found = vec![&hidden, &shown];
        assert_eq!(
            pick(&found, None, "Relogio").unwrap().name,
            "Relogio digital"
        );
    }

    #[test]
    fn marks_dedupe_and_number() {
        let snap = Snapshot {
            elements: vec![
                el("A", "push button", &["Press"], &["showing"]),
                el("A", "push button", &["Press"], &["showing"]),
                el("B", "label", &[], &["showing"]),
            ],
            visited: 3,
            truncated: false,
            elapsed_ms: 1,
            apps: vec!["plasmashell".into()],
        };
        let marks = marks_from_snapshot(&snap, (1920, 1080), 10);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].mark, 1);
        assert_eq!(marks[1].mark, 2);
    }

    #[test]
    fn state_bits_decode() {
        let words = vec![(1u32 << 25) | (1u32 << 30) | (1u32 << 12)];
        let names = state_names(&words);
        assert!(names.contains(&"showing".to_owned()));
        assert!(names.contains(&"visible".to_owned()));
        assert!(names.contains(&"focused".to_owned()));
    }

    #[test]
    fn template_finds_planted_patch() {
        let dir = std::env::temp_dir().join(format!("deskdive-a11y-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut hay = image::RgbaImage::from_pixel(120, 90, image::Rgba([30, 30, 30, 255]));
        let mut needle = image::RgbaImage::new(16, 12);
        for (x, y, p) in needle.enumerate_pixels_mut() {
            let v = ((x * 37 + y * 91) % 256) as u8;
            *p = image::Rgba([v, v, v, 255]);
        }
        image::imageops::overlay(&mut hay, &needle, 57, 41);
        let hay_path = dir.join("hay.png");
        let needle_path = dir.join("needle.png");
        hay.save(&hay_path).unwrap();
        needle.save(&needle_path).unwrap();
        let mark = template_mark(&hay_path, &needle_path, 1, (120, 90), 0.9).unwrap();
        assert_eq!((mark.bounds.x, mark.bounds.y), (57, 41));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
