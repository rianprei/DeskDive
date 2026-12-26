//! Destructive proposals are held before any desktop input or native launch.
use super::*;

impl ControlConfig {
    /// Apply a more restrictive override before handing the configuration to
    /// the owner. No model update or client envelope can change this floor.
    pub fn restrict_execution_mode(&mut self, proposed: ExecutionMode) {
        if proposed.is_stricter_than(self.execution_mode) {
            self.execution_mode = proposed;
        }
    }
}

pub(super) const INEFFECTIVE_REASON: &str =
    "Paused after three actions without screen or focus progress";

#[derive(Default)]
pub(super) struct ProgressGuard {
    ineffective: u8,
    pending: Option<Observation>,
}

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture(Box<Observation>),
}

impl ProgressGuard {
    pub fn can_defer(&self) -> bool {
        self.ineffective < 2 && self.pending.is_none()
    }

    pub fn captured(&mut self, frame: &Observation) {
        if self
            .pending
            .as_ref()
            .is_some_and(|before| before.observation_id != frame.observation_id)
            && let Some(before) = self.pending.take()
        {
            // Only the first two samples may wait for the next capture.
            self.record(ActionProgress::Compared(progressed(&before, frame)));
        }
    }

    pub fn observe(&mut self, before: &Observation, after: &Observation) {
        if self.ineffective > 0 && progressed(before, after) {
            self.ineffective = 0;
        }
    }

    pub fn record(&mut self, sample: ActionProgress) -> bool {
        let progress = match sample {
            ActionProgress::Compared(value) => value,
            ActionProgress::AwaitingCapture(before) => {
                self.pending = Some(*before);
                return false;
            }
        };
        self.ineffective = if progress {
            0
        } else {
            self.ineffective.saturating_add(1)
        };
        self.ineffective >= 3
    }
}

pub(super) fn progressed_for(is_move: bool, before: &Observation, after: &Observation) -> bool {
    if is_move
        && let (Some(prev), Some(next)) = (before.pointer, after.pointer)
        && (prev.point.x - next.point.x).hypot(prev.point.y - next.point.y) > 1e-3
    {
        return true;
    }
    progressed(before, after)
}

pub(super) fn progressed(before: &Observation, after: &Observation) -> bool {
    use crate::frame::{FrameGate, OsDelta, RoiComparison};
    // FrameGate owns the 256x160 signatures. Check actual pixels as well:
    // a caret can change a bin, and a small edit can vanish in its average.
    let mut frames = FrameGate::default();
    frames.observe(before);
    frames.mark_sent(before.observation_id);
    let delta = frames.observe(after);
    delta.os_delta != OsDelta::default()
        || before.monitors != after.monitors
        || matches!(
            frames.compare_roi(before, after, delta.dirty_rect.unwrap_or(before.bounds)),
            RoiComparison::MeaningfulChange
        )
}

const REPEAT_ACTION_LIMIT: usize = 4;
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<(Update, Option<Rect>)>,
    streak: usize,
}

impl RepeatGuard {
    pub(super) fn blocks(&mut self, update: &Update, bounds: Option<Rect>) -> bool {
        // Games legitimately repeat the same hold (walk, mine) or camera turn
        // many times in a row; those never count toward a stuck-loop streak.
        if matches!(
            update,
            Update::Ready(Action::Hold { .. } | Action::Look { .. })
        ) {
            self.reset();
            return false;
        }
        if self
            .last
            .as_ref()
            .is_some_and(|(last, last_bounds)| identical(last, update, *last_bounds, bounds))
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
        }
        self.last = Some((update.clone(), bounds));
        self.streak >= REPEAT_ACTION_LIMIT
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

fn identical(a: &Update, b: &Update, a_bounds: Option<Rect>, b_bounds: Option<Rect>) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => a_button == b_button && a_count == b_count && same_point(*a, *b, a_bounds, b_bounds),
        _ => a == b,
    }
}

fn same_point(a: NormPoint, b: NormPoint, a_bounds: Option<Rect>, b_bounds: Option<Rect>) -> bool {
    if let (Some(a_bounds), Some(b_bounds)) = (a_bounds, b_bounds)
        && a_bounds != b_bounds
    {
        let position = |point: NormPoint, bounds: Rect| {
            (
                f64::from(bounds.x) + point.x * f64::from(bounds.width.saturating_sub(1)),
                f64::from(bounds.y) + point.y * f64::from(bounds.height.saturating_sub(1)),
            )
        };
        let (ax, ay) = position(a, a_bounds);
        let (bx, by) = position(b, b_bounds);
        let extent = f64::from(
            a_bounds
                .width
                .max(b_bounds.width)
                .max(a_bounds.height)
                .max(b_bounds.height)
                .max(1),
        );
        let tolerance = REPEAT_CLICK_TOLERANCE * extent;
        return (ax - bx).abs() <= tolerance && (ay - by).abs() <= tolerance;
    }
    (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
}

/// Local control verbs are never forwarded as remote prompts. Authority for
/// the memory store still comes exclusively from the stamped ingress origin.
pub(super) fn local_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    match verb
        .trim_start_matches('/')
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .as_str()
    {
        "remember" | "reset_session" | "resetsession" | "reset-session" | "reset_safety" => true,
        "reset" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("session") || s.eq_ignore_ascii_case("safety")),
        "write" | "append" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("memory.md")),
        _ => false,
    }
}

fn shell(text: &str) -> bool {
    deny_readings(text)
        .iter()
        .any(|reading| shell_words(reading))
}

fn shell_words(text: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|word| {
            matches!(
                word,
                "rm" | "rmdir"
                    | "del"
                    | "erase"
                    | "shred"
                    | "unlink"
                    | "mkfs"
                    | "dd"
                    | "wipefs"
                    | "truncate"
                    | "chmod"
                    | "chown"
                    | "chgrp"
                    | "setfacl"
                    | "remove-item"
                    | "diskpart"
                    | "icacls"
                    | "revoke"
                    | "grant"
            )
        })
}

/// The text as the shell may read it: every distinct reading of the same typed
/// text, so undoing an obfuscation can only add a deny, never lose one.
fn deny_readings(text: &str) -> Vec<String> {
    let spaced = split_continuations(text)
        .replace("${IFS}", " ")
        .replace("$IFS", " ");
    let joined = join_continuations(text);
    let mut out = Vec::new();
    for base in [spaced, joined] {
        let decoded = ansi_c(&base);
        for reading in [base, decoded] {
            let reading = unquote(&reading);
            out.push(unescape(&reading));
            out.push(reading);
        }
    }
    out
}

/// A backslash before a line break continues the command; the shell joins the
/// lines with nothing between them ("su" Return "do" is "sudo").
fn join_continuations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('\n' | '\r')) {
            while matches!(chars.peek(), Some('\n' | '\r')) {
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The same continuation kept as a space, so "sudo \" Return "ls" still reads
/// as sudo followed by its arguments.
fn split_continuations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('\n' | '\r')) {
            while matches!(chars.peek(), Some('\n' | '\r')) {
                chars.next();
            }
            out.push(' ');
            continue;
        }
        out.push(c);
    }
    out
}

/// Decodes bash ANSI-C quoting ($'\x72'm is rm). A NUL escape drops the rest of
/// its string, as bash does; an unterminated string stays as typed.
fn ansi_c(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("$'") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        loop {
            let Some(c) = rest.chars().next() else {
                return out;
            };
            if c == '\'' {
                rest = &rest[1..];
                break;
            }
            if c != '\\' {
                out.push(c);
                rest = &rest[c.len_utf8()..];
                continue;
            }
            let (ch, used) = ansi_escape(rest);
            rest = &rest[used..];
            if ch == '\0' {
                rest = rest.find('\'').map_or("", |i| &rest[i + 1..]);
                break;
            }
            out.push(ch);
        }
    }
    out.push_str(rest);
    out
}

/// One escape of an ANSI-C body, with how many bytes of tail it used. Tail
/// starts with the backslash. An unknown escape keeps its character.
fn ansi_escape(tail: &str) -> (char, usize) {
    let bytes = tail.as_bytes();
    if bytes.len() < 2 {
        return ('\\', 1);
    }
    let c = bytes[1] as char;
    let simple = match c {
        'a' => Some('\x07'),
        'b' => Some('\x08'),
        'e' | 'E' => Some('\x1b'),
        'f' => Some('\x0c'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\x0b'),
        '\\' => Some('\\'),
        '\'' => Some('\''),
        '"' => Some('"'),
        '?' => Some('?'),
        _ => None,
    };
    if let Some(ch) = simple {
        return (ch, 2);
    }
    let (base, max, start) = match c {
        'x' => (16, 2, 2),
        'u' => (16, 4, 2),
        'U' => (16, 8, 2),
        '0'..='7' => (8, 3, 1),
        _ => return (c, 2),
    };
    let mut value = 0u32;
    let mut used = 0;
    for &b in &bytes[start..] {
        let Some(digit) = (b as char).to_digit(base) else {
            break;
        };
        value = value.saturating_mul(base).saturating_add(digit);
        used += 1;
        if used == max {
            break;
        }
    }
    if used == 0 {
        return (c, 2);
    }
    (char::from_u32(value).unwrap_or('\u{fffd}'), start + used)
}

/// Quotes inside or around a bare word vanish in the shell: ba''sh is bash.
fn unquote(text: &str) -> String {
    text.chars().filter(|c| !matches!(c, '\'' | '"')).collect()
}

/// The shell drops a backslash before a letter, digit, - . or /: s\udo is sudo.
/// Not before _: sudo\_ stays the word sudo_.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && chars
                .peek()
                .is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, '.' | '/' | '-'))
        {
            continue;
        }
        out.push(c);
    }
    out
}

/// Whether a $'...' escape decodes to an ASCII letter or digit, the stuff of a
/// command name ($'\x73'udo). Such text is reviewed even when the deny list does
/// not name the command.
fn ansi_c_spells_command(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("$'") {
        rest = &rest[start + 2..];
        loop {
            let Some(c) = rest.chars().next() else {
                return false;
            };
            if c == '\'' {
                rest = &rest[1..];
                break;
            }
            if c != '\\' {
                rest = &rest[c.len_utf8()..];
                continue;
            }
            let (ch, used) = ansi_escape(rest);
            if ch.is_ascii_alphanumeric() {
                return true;
            }
            rest = &rest[used..];
        }
    }
    false
}

pub(super) fn destructive(label: &str) -> bool {
    // These labels are often embedded in unsegmented button text.
    if [
        "删除", "刪除", "移除", "清空", "支付", "付款", "转账", "轉帳", "发送", "發送", "确认",
        "確認", "提交", "覆盖", "覆蓋", "购买", "購買", "授权", "授權", "削除", "送信", "支払",
        "購入", "삭제", "전송", "결제",
    ]
    .iter()
    .any(|word| label.contains(word))
    {
        return true;
    }
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() || matches!(c, '\u{3400}'..='\u{9fff}'))
        .any(|word| {
            matches!(
                word,
                "delete"
                    | "eliminar"
                    | "borrar"
                    | "enviar"
                    | "pagar"
                    | "comprar"
                    | "supprimer"
                    | "effacer"
                    | "envoyer"
                    | "payer"
                    | "acheter"
                    | "löschen"
                    | "senden"
                    | "bezahlen"
                    | "kaufen"
                    | "excluir"
                    | "apagar"
                    | "удалить"
                    | "отправить"
                    | "оплатить"
                    | "remove"
                    | "trash"
                    | "erase"
                    | "send"
                    | "submit"
                    | "purchase"
                    | "buy"
                    | "pay"
                    | "checkout"
                    | "publish"
                    | "grant"
                    | "revoke"
                    | "permissions"
                    | "permission"
                    | "approve"
                    | "allow"
                    | "filedelete"
                    | "externalsend"
                    | "terminalexec"
                    | "exec"
                    | "execute"
                    | "shell"
                    | "terminal"
            )
        })
}

/// Whether an update acts on the desktop (moves or clicks the pointer, presses
/// keys, types, opens or focuses things) as opposed to looking at it, drawing on
/// the HUD or stopping. Matched exhaustively, so a new kind of update has to be
/// placed on one side or the other.
pub(super) fn acts_on_desktop(update: &Update) -> bool {
    match update {
        Update::SemanticAction { .. } | Update::Block(_) => true,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Hold { .. }
            | Action::Look { .. }
            | Action::Text(_) => true,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => false,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            false
        }
    }
}

pub(super) fn single_backspace(update: &Update) -> bool {
    matches!(update, Update::Ready(Action::Key { chord }) if matches!(chord.as_slice(), [key] if key.eq_ignore_ascii_case("backspace")))
}

pub(super) fn editable(observation: &Observation) -> bool {
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.editable)
        == Some(true)
}

fn has_control_key(text: &str) -> bool {
    text.contains(['\r', '\n', '\x08', '\x7f'])
}

/// Freefall's TypedLine: text typed since the last Return. A Return re-checks
/// the whole line, so a command split across turns is only visible joined.
/// Tracking can only add review, never remove it.
#[derive(Default)]
pub(super) struct TypedLine {
    text: String,
    overflow: bool,
}

impl TypedLine {
    const CAP: usize = 4000;

    pub fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // Fragments join on a boundary: "rm" + "-rf /" must read as "rm -rf /".
        if !self.text.is_empty()
            && !self.text.ends_with(char::is_whitespace)
            && !text.starts_with(char::is_whitespace)
        {
            self.text.push(' ');
        }
        self.text.push_str(text);
        if self.text.len() > Self::CAP {
            let cut = self.text.len() - Self::CAP;
            self.text.drain(..cut);
            self.overflow = true;
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.overflow = false;
    }

    /// A Return over an overflowing line, or a line that reads as a command,
    /// asks.
    pub fn asks(&self) -> bool {
        self.overflow || shell(&self.text) || has_control_key(&self.text)
    }
}

/// Return, Enter and the terminal line-run chords Control+M and Control+J.
pub(super) fn is_return_chord(chord: &[String]) -> bool {
    let keys: Vec<String> = chord.iter().map(|key| key.to_ascii_lowercase()).collect();
    let is = |expected: &[&str]| keys.iter().map(String::as_str).eq(expected.iter().copied());
    is(&["enter"])
        || is(&["return"])
        || is(&["kp_enter"])
        || is(&["control", "m"])
        || is(&["ctrl", "m"])
        || is(&["control", "j"])
        || is(&["ctrl", "j"])
}

pub(super) fn requires_review(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            let keys = chord
                .split(['+', ' '])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            let command = keys.iter().any(|key| {
                matches!(
                    *key,
                    "ctrl" | "control" | "cmd" | "meta" | "command" | "super" | "win"
                )
            });
            keys.iter().any(|key| {
                matches!(
                    *key,
                    "delete" | "del" | "backspace" | "enter" | "return" | "kp_enter"
                ) || (command && matches!(*key, "w" | "q"))
                    || ((keys.contains(&"win") || keys.contains(&"super"))
                        && matches!(*key, "r" | "l"))
                    || (keys.contains(&"alt") && *key == "f4")
                    || (keys.contains(&"ctrl") && *key == "f4")
            })
        }
        Update::Ready(Action::Text(text)) => {
            shell(text) || has_control_key(text) || ansi_c_spells_command(text)
        }
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => destructive(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            destructive(intent)
                || shell(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
                || (intent.eq_ignore_ascii_case("clipboard_paste") && has_control_key(target))
        }
        Update::Block(block) => {
            let steps = block.steps();
            // A command split across steps is only visible joined.
            let joined = steps
                .iter()
                .map(|step| match step {
                    ActionBlockStep::TypeText { text } => text.clone(),
                    ActionBlockStep::PressKey { chord } => chord.join("+"),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join(" ");
            steps
                .iter()
                .any(|step| requires_review(&Update::Ready(step.clone().into())))
                || shell(&joined)
        }
        _ => false,
    }
}

/// Typed text that reads as a shell command (same detection as the
/// review floor above). Lets the `[review]` policy classify it as a
/// shell action instead of plain typing.
pub(super) fn shell_like_text(update: &Update) -> bool {
    matches!(update, Update::Ready(Action::Text(text)) if shell(text) || has_control_key(text) || ansi_c_spells_command(text))
}

pub(super) fn summary(update: &Update) -> String {
    let detail = match update {
        Update::Block(block) => format!("Run {} steps", block.steps().len()),
        Update::Ready(Action::Key { chord }) => chord.join("+"),
        Update::Ready(Action::Wait(delay)) => format!("Wait {} ms", delay.as_millis()),
        Update::Ready(Action::Hold { chord, ms }) => format!("Hold {} {ms}ms", chord.join("+")),
        Update::Ready(Action::Text(text)) => format!("Type {text}"),
        Update::Ready(Action::Click {
            target: Target::Query(label),
            ..
        }) => format!("Click {label}"),
        Update::Ready(Action::Drag {
            to: Target::Query(label),
            ..
        }) => format!("Drag to {label}"),
        Update::SemanticAction {
            expected_effect, ..
        } if destructive(expected_effect) => expected_effect.clone(),
        Update::SemanticAction { intent, target, .. } => format!("{intent} {target}"),
        _ => crate::ui_copy::STATUS_REVIEWING.to_owned(),
    };
    detail.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn details(update: &Update) -> std::sync::Arc<crate::overlay::ReviewDetails> {
    use crate::overlay::{ReviewAction, ReviewDetails};
    let target_text = |t: &Target| match t {
        Target::Query(q) => Some(q.trim().to_owned()).filter(|s| !s.is_empty()),
        Target::Point(p) => Some(format!("{:.0}%, {:.0}%", p.x * 100., p.y * 100.)),
    };
    let d = match update {
        Update::Block(block) => ReviewDetails {
            action: ReviewAction::Block {
                steps: block.steps().len(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Move { target }) => ReviewDetails {
            action: ReviewAction::Move,
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Click {
            target,
            button,
            count,
        }) => ReviewDetails {
            action: ReviewAction::Click {
                button: *button,
                count: *count,
            },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Drag { from, to }) => ReviewDetails {
            action: ReviewAction::Drag,
            target: target_text(from)
                .zip(target_text(to))
                .map(|(a, b)| format!("{a} -> {b}")),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Scroll { target, delta }) => ReviewDetails {
            action: ReviewAction::Scroll { delta: *delta },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Key { chord }) => ReviewDetails {
            action: ReviewAction::Key {
                chord: chord.clone(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Text(text)) => ReviewDetails {
            action: ReviewAction::Text {
                characters: text.chars().count(),
            },
            target: Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty()),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Wait(delay)) => ReviewDetails {
            action: ReviewAction::Wait {
                ms: delay.as_millis() as u64,
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            let action = match intent.to_ascii_lowercase().as_str() {
                "clipboard_paste" | "paste" => ReviewAction::Paste { characters: None },
                "launch_app" | "launch" => ReviewAction::LaunchApp,
                "open_url" => ReviewAction::OpenUrl,
                "focus_window" | "focus" => ReviewAction::FocusWindow,
                _ => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                },
            };
            ReviewDetails {
                action,
                target: Some(target.trim().to_owned()).filter(|s| !s.is_empty()),
                application: None,
                display: None,
                effect: Some(expected_effect.trim().to_owned()).filter(|s| !s.is_empty()),
            }
        }
        _ => ReviewDetails {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: Some(summary(update)),
            application: None,
            display: None,
            effect: None,
        },
    };
    std::sync::Arc::new(d)
}

// The frozen observation has no element identity. Require the same focus,
// display layout and pixels around the focused window and pinned target.
// The human pointer can move independently of the target during confirmation.
pub(super) fn recheck(before: &Observation, after: &Observation, pin: &ResolvedAction) -> Gate {
    let target_roi = match pin.step {
        ResolvedStep::Move(target)
        | ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. } => motion::target_roi(before.bounds, target, None),
        ResolvedStep::Drag { from, to } => motion::target_roi(before.bounds, from, Some(to)),
        _ => None,
    };
    recheck_pixels(before, after, target_roi)
}

fn recheck_pixels(before: &Observation, after: &Observation, target_roi: Option<Rect>) -> Gate {
    const MAX_CHANNEL_DRIFT: u8 = 8;
    if before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window != after.active_window
        || before.frame.dimensions() != after.frame.dimensions()
    {
        return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
    }
    let (w, h) = before.frame.dimensions();
    let map = |roi| crate::frame::frame_roi(before, roi);
    let window_bounds = before
        .active_window
        .as_ref()
        .and_then(|window| window.bounds);
    // A top-level window's outermost pixels belong to the compositor: a thin,
    // translucent border and rounded corners show whatever lies behind the
    // window, so a repaint there is not a change to the confirmed content.
    let interior = window_bounds.and_then(window_interior);
    let window = interior
        .and_then(|bounds| clip_to_capture(bounds, before.bounds))
        .and_then(map);
    let corners: Vec<(u32, u32, u32, u32)> = interior
        .map(|bounds| window_corners(bounds, corner_radius(before, bounds)))
        .into_iter()
        .flatten()
        .filter_map(|corner| clip_to_capture(corner, before.bounds))
        .filter_map(map)
        .collect();
    let in_corner = |col: u32, row: u32| {
        corners
            .iter()
            .any(|&(x, y, w, h)| (x..x + w).contains(&col) && (y..y + h).contains(&row))
    };
    let target = target_roi.and_then(map);
    let (primary, extra) = match (window, target_roi, target) {
        (Some(window), None, _) => (window, None),
        (Some(window), Some(_), Some(target)) => (window, Some(target)),
        _ => ((0, 0, w, h), None),
    };
    let (px, py, pw, ph) = primary;
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    let mut changed = 0u32;
    for (x, y, width, height) in
        std::iter::once(primary).chain(extra.filter(|extra| *extra != primary))
    {
        for row in y..y + height {
            for col in x..x + width {
                let a = before.frame.get_pixel(col, row).0;
                let b = after.frame.get_pixel(col, row).0;
                if (0..4).all(|i| a[i].abs_diff(b[i]) <= MAX_CHANNEL_DRIFT) {
                    continue;
                }
                let is_primary = (x, y, width, height) == primary;
                if is_primary && window.is_some() && in_corner(col, row) {
                    continue;
                }
                // Count a changed pixel in the overlap only once.
                if !is_primary
                    && window.is_some()
                    && (px..px + pw).contains(&col)
                    && (py..py + ph).contains(&row)
                    && !in_corner(col, row)
                {
                    continue;
                }
                changed += 1;
                left = left.min(col);
                right = right.max(col + 1);
                top = top.min(row);
                bottom = bottom.max(row + 1);
                if right - left > 2 || bottom - top > 48 {
                    return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
                }
            }
        }
    }
    if changed == 0 || (bottom - top >= 4 && changed == (right - left) * (bottom - top)) {
        Gate::Allow
    } else {
        Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into())
    }
}

/// Compositor border drawn over the edge of a top-level window, in physical pixels.
const WINDOW_BORDER: u32 = 1;
/// Largest rounded-corner radius of a top-level window, in logical pixels.
const WINDOW_CORNER: f64 = 8.0;

fn window_interior(bounds: Rect) -> Option<Rect> {
    let inset = WINDOW_BORDER;
    (bounds.width > 2 * inset && bounds.height > 2 * inset).then(|| Rect {
        x: bounds.x + inset as i32,
        y: bounds.y + inset as i32,
        width: bounds.width - 2 * inset,
        height: bounds.height - 2 * inset,
    })
}

fn corner_radius(obs: &Observation, window: Rect) -> u32 {
    let scale = obs
        .monitors
        .iter()
        .find(|m| m.bounds.contains(window.x, window.y))
        .map_or(1.0, |m| m.scale_factor);
    // The border inset already covers one pixel of the curve.
    ((WINDOW_CORNER * scale).ceil() as u32).saturating_sub(WINDOW_BORDER)
}

fn window_corners(interior: Rect, radius: u32) -> Vec<Rect> {
    let r = radius.min(interior.width / 2).min(interior.height / 2);
    if r == 0 {
        return Vec::new();
    }
    let right = interior.x + (interior.width - r) as i32;
    let bottom = interior.y + (interior.height - r) as i32;
    [
        (interior.x, interior.y),
        (right, interior.y),
        (interior.x, bottom),
        (right, bottom),
    ]
    .into_iter()
    .map(|(x, y)| Rect {
        x,
        y,
        width: r,
        height: r,
    })
    .collect()
}

fn clip_to_capture(roi: Rect, capture: Rect) -> Option<Rect> {
    let x = roi.x.max(capture.x);
    let y = roi.y.max(capture.y);
    let right = |r: Rect| i64::from(r.x) + i64::from(r.width);
    let bottom = |r: Rect| i64::from(r.y) + i64::from(r.height);
    let width = right(roi).min(right(capture)) - i64::from(x);
    let height = bottom(roi).min(bottom(capture)) - i64::from(y);
    (width > 0 && height > 0).then_some(Rect {
        x,
        y,
        width: width as u32,
        height: height as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs_with(frame: image::RgbaImage) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: frame.width(),
                height: frame.height(),
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    #[test]
    fn shell_obfuscation_cannot_hide_a_deny() {
        for text in [
            "rm -rf /",
            "RM -RF /",
            r"r\m -rf /",
            r"rm$IFS-rf$IFS/",
            r"rm${IFS}-rf /",
            r#"ba''sh -c 'rm -rf /'"#,
            "su\\\n-do rm -rf /",
            r"$'\x72'm -rf /",
            r"$'\162'm -rf /",
            r"ch''mod 777 file",
            r"shred -u file",
        ] {
            assert!(shell(text), "{text:?} must read as a deny");
        }
        for text in ["echo hello", "git status", "ls -la", "format document"] {
            assert!(!shell(text), "{text:?} must stay allowed");
        }
    }

    #[test]
    fn ansi_c_escape_spelling_a_command_name_asks() {
        assert!(ansi_c_spells_command(r"$'\x73'udo ls"));
        assert!(ansi_c_spells_command(r"$'\163'h"));
        assert!(!ansi_c_spells_command(r"$'It\x27s'"));
        assert!(!ansi_c_spells_command(r"cut -d $'\x3a'"));
        assert!(!ansi_c_spells_command(r"echo $'\n'"));
    }

    #[test]
    fn recheck_ignores_isolated_vertical_caret_blink_but_blocks_other_edits() {
        let base = image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());

        let mut caret = base.clone();
        for y in 10..26 {
            caret.put_pixel(20, y, image::Rgba([240, 240, 240, 255]));
        }
        assert_eq!(recheck_pixels(&before, &obs_with(caret), None), Gate::Allow);

        let mut dot = base.clone();
        dot.put_pixel(20, 10, image::Rgba([240, 240, 240, 255]));
        assert!(matches!(
            recheck_pixels(&before, &obs_with(dot), None),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));

        let mut wide = base;
        for y in 10..26 {
            for x in 20..23 {
                wide.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck_pixels(&before, &obs_with(wide), None),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));
    }

    const WINDOW: Rect = Rect {
        x: 16,
        y: 8,
        width: 32,
        height: 32,
    };

    fn focused(bounds: Rect) -> Observation {
        let mut obs = obs_with(image::RgbaImage::new(64, 48));
        obs.active_window = Some(crate::desktop::WindowInfo {
            id: "window".into(),
            title: "Test".into(),
            app: None,
            editable: None,
            bounds: Some(bounds),
        });
        obs
    }

    fn changed(before: &Observation, x: u32, y: u32, width: u32, height: u32) -> Observation {
        let mut after = before.clone();
        let frame = Arc::make_mut(&mut after.frame);
        for row in y..y + height {
            for col in x..x + width {
                frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
            }
        }
        after
    }

    fn assert_drift(gate: Gate) {
        assert_eq!(
            gate,
            Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into())
        );
    }

    #[test]
    fn recheck_ignores_video_and_clock_outside_the_window() {
        let before = focused(WINDOW);
        let after = changed(&changed(&before, 0, 0, 12, 24), 56, 44, 8, 4);
        assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
    }

    #[test]
    fn recheck_blocks_an_edit_inside_the_window() {
        let before = focused(WINDOW);
        assert_drift(recheck_pixels(
            &before,
            &changed(&before, 32, 24, 1, 1),
            None,
        ));
    }

    #[test]
    fn recheck_ignores_the_backdrop_through_the_window_border() {
        // #149: the translucent top border showed a repaint behind the window.
        let before = focused(WINDOW);
        let after = changed(&before, 30, 8, 3, 1);
        assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
        let after = changed(&before, 47, 20, 1, 3);
        assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
    }

    #[test]
    fn recheck_ignores_the_backdrop_in_rounded_corners_only() {
        let before = focused(WINDOW);
        // Corner squares of the interior (17, 9, 30, 30) with radius 7.
        for (x, y) in [(17, 9), (40, 9), (17, 32), (40, 32)] {
            let after = changed(&before, x, y, 7, 7);
            assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
        }
        assert_drift(recheck_pixels(
            &before,
            &changed(&before, 24, 9, 1, 1),
            None,
        ));
        assert_drift(recheck_pixels(
            &before,
            &changed(&before, 17, 16, 1, 1),
            None,
        ));
    }

    #[test]
    fn recheck_still_guards_a_pinned_target_in_a_window_corner() {
        let before = focused(WINDOW);
        let target = Rect {
            x: 17,
            y: 9,
            width: 4,
            height: 4,
        };
        let after = changed(&before, 18, 10, 1, 1);
        assert_drift(recheck_pixels(&before, &after, Some(target)));
        assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
    }

    #[test]
    fn recheck_scales_the_corner_radius_with_the_window_monitor() {
        let mut before = focused(WINDOW);
        let monitor = |x, scale_factor| crate::desktop::MonitorInfo {
            id: format!("m{x}"),
            bounds: Rect {
                x,
                y: 0,
                width: 32,
                height: 48,
            },
            work_area: None,
            scale_factor,
            primary: x == 0,
        };
        before.monitors = vec![monitor(0, 1.5), monitor(32, 1.0)];
        // ceil(8 * 1.5) - 1 = 11 pixels from the interior corner.
        let after = changed(&before, 27, 19, 1, 1);
        assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
        assert_drift(recheck_pixels(
            &before,
            &changed(&before, 28, 20, 1, 1),
            None,
        ));
    }

    #[test]
    fn recheck_allows_a_caret_inside_the_window() {
        let before = focused(WINDOW);
        let after = changed(&changed(&before, 20, 10, 2, 16), 0, 0, 12, 24);
        assert_eq!(recheck_pixels(&before, &after, None), Gate::Allow);
    }

    #[test]
    fn recheck_uses_the_whole_frame_without_window_bounds() {
        let mut before = focused(WINDOW);
        before.active_window.as_mut().unwrap().bounds = None;
        assert_drift(recheck_pixels(&before, &changed(&before, 0, 0, 1, 1), None));
        before.active_window = None;
        assert_drift(recheck_pixels(&before, &changed(&before, 0, 0, 1, 1), None));
    }

    #[test]
    fn recheck_maps_window_into_a_reduced_capture_with_a_desktop_offset() {
        let mut before = focused(Rect {
            x: -84,
            y: 66,
            ..WINDOW
        });
        before.bounds = Rect {
            x: -100,
            y: 50,
            width: 127,
            height: 95,
        };
        // At half scale the window spans (8, 8) to (24, 24); its center counts,
        // its compositor border does not.
        assert_drift(recheck_pixels(
            &before,
            &changed(&before, 16, 16, 1, 1),
            None,
        ));
        assert_eq!(
            recheck_pixels(&before, &changed(&before, 8, 8, 1, 1), None),
            Gate::Allow
        );
        assert_eq!(
            recheck_pixels(&before, &changed(&before, 25, 24, 1, 1), None),
            Gate::Allow
        );
    }

    #[test]
    fn recheck_clips_a_partially_visible_window() {
        let before = focused(Rect {
            x: -8,
            y: 32,
            ..WINDOW
        });
        assert_drift(recheck_pixels(
            &before,
            &changed(&before, 0, 47, 1, 1),
            None,
        ));
        assert_eq!(
            recheck_pixels(&before, &changed(&before, 24, 47, 1, 1), None),
            Gate::Allow
        );
    }

    #[test]
    fn recheck_includes_the_pinned_target_outside_the_window() {
        let before = focused(WINDOW);
        let pin = ResolvedAction {
            observation_id: before.observation_id,
            bounds: before.bounds,
            step: ResolvedStep::Click {
                target: HudTarget {
                    point: (57, 14),
                    bounds: Some(Rect {
                        x: 54,
                        y: 10,
                        width: 6,
                        height: 8,
                    }),
                },
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
        };
        assert_drift(recheck(&before, &changed(&before, 57, 14, 1, 1), &pin));
        assert_eq!(
            recheck(&before, &changed(&before, 50, 14, 1, 1), &pin),
            Gate::Allow
        );
    }

    #[test]
    fn recheck_counts_a_caret_in_both_regions_once() {
        let before = focused(WINDOW);
        let after = changed(&before, 20, 10, 2, 16);
        assert_eq!(recheck_pixels(&before, &after, Some(WINDOW)), Gate::Allow);
        let overlap = Rect { x: 20, ..WINDOW };
        assert_eq!(recheck_pixels(&before, &after, Some(overlap)), Gate::Allow);
    }

    #[test]
    fn progress_counts_a_dot_edit_but_not_a_caret_blink() {
        // The progress guard trusts compare_roi: a 4x4 dot appearing is real
        // progress, a blinking caret is not, and a disconnected glyph edit
        // (dot over stem, like a typed i) is progress too.
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());
        let paint = |blocks: &[(u32, u32, u32, u32)]| {
            let mut frame = base.clone();
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
                    }
                }
            }
            obs_with(frame)
        };
        assert!(progressed(&before, &paint(&[(50, 40, 4, 4)])));
        assert!(progressed(
            &before,
            &paint(&[(50, 40, 2, 2), (50, 44, 2, 10)])
        ));
        assert!(!progressed(&before, &paint(&[(50, 40, 2, 16)])));
    }

    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn typed_line_joins_fragments_and_asks_on_a_command() {
        let mut line = gate::TypedLine::default();
        assert!(!line.asks());
        line.push("echo");
        assert!(!line.asks());
        line.push("hello");
        assert!(!line.asks(), "the joined line is benign");
        line.clear();
        line.push("rm");
        line.push("-rf /");
        assert!(line.asks(), "the joined line reads as a command");
        line.clear();
        assert!(!line.asks());
    }

    #[test]
    fn typed_line_overflow_always_asks() {
        let mut line = gate::TypedLine::default();
        line.push(&"a".repeat(4001));
        assert!(line.asks(), "an overflowing line asks");
        line.clear();
        assert!(!line.asks());
    }

    #[test]
    fn return_chords_cover_enter_and_terminal_line_runs() {
        for chord in [
            vec!["return".to_string()],
            vec!["Enter".to_string()],
            vec!["kp_enter".to_string()],
            vec!["ctrl".to_string(), "m".to_string()],
            vec!["control".to_string(), "J".to_string()],
        ] {
            assert!(gate::is_return_chord(&chord), "{chord:?}");
        }
        for chord in [
            vec!["space".to_string()],
            vec!["ctrl".to_string(), "r".to_string()],
            vec!["shift".to_string(), "return".to_string()],
        ] {
            assert!(!gate::is_return_chord(&chord), "{chord:?}");
        }
    }

    #[test]
    fn a_command_split_across_block_steps_still_asks() {
        let block = |steps| Update::Block(ActionBlock::new(steps).unwrap());
        assert!(requires_review(&block(vec![
            ActionBlockStep::TypeText { text: "rm".into() },
            ActionBlockStep::PressKey {
                chord: vec!["space".into()]
            },
            ActionBlockStep::TypeText {
                text: "-rf /".into()
            },
        ])));
        assert!(!requires_review(&block(vec![
            ActionBlockStep::TypeText {
                text: "echo hello".into()
            },
            ActionBlockStep::PressKey {
                chord: vec!["space".into()]
            },
        ])));
    }

    #[test]
    fn repeated_holds_and_looks_are_never_blocked() {
        let mut guard = RepeatGuard::default();
        let hold = Update::Ready(Action::Hold {
            chord: vec!["w".into()],
            ms: 2000,
        });
        let look = Update::Ready(Action::Look { dx: 300, dy: 0 });
        for _ in 0..10 {
            assert!(!guard.blocks(&hold, None));
            assert!(!guard.blocks(&look, None));
        }
        for _ in 0..10 {
            assert!(!guard.blocks(&hold, None));
        }
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        for step in 0..5 {
            let offset = f64::from(step) * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update, None), step >= 3);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..4 {
            let x = if step < 3 { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1), None),
                step == 3
            );
        }
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original, None));
            }
            assert!(!guard.blocks(&different, None));
            assert!(!guard.blocks(&original, None));
        }
    }
}
