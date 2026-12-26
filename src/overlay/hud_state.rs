//! HUD state machine: Listening / Thinking / Speaking / Error on top of the
//! session pill, plus the short redacted history shown on the pill.
//!
//! Speaking has exactly one source of truth. In this base that is the
//! owner's [`SpeakingFlag`], written by brain-audio playback and by the
//! local TTS waiter threads. When the TTS queue lands (frente 4:
//! `queue.is_speaking()` / `mic_gated()` / `stop_from_ui()`), the queue
//! replaces the flag as the writer and this machine only reads it through
//! [`SpeakingSource`] (`sync_speaking`) or the `Speaking(bool)` cue carrying
//! `queue.is_speaking()`. The machine never keeps a second speaking counter.
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::i18n::{I18nCatalog, Locale, MsgKey};

use super::PillState;

pub const HISTORY_CAPACITY: usize = 5;
pub const HISTORY_TEXT_CHARS: usize = 96;
const REDACTED: &str = "[redigido]";

/// The three real failure paths that surface on the HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudErrorKind {
    /// Brain stream/transport failed (`brain_error`).
    Brain,
    /// Speech recognition stream failed (STT `Err`).
    Speech,
    /// A desktop action was denied or failed (review cancel, Failed/Nack).
    Action,
}

impl HudErrorKind {
    pub fn msg_key(self) -> MsgKey {
        match self {
            Self::Brain => MsgKey::ErrHudBrain,
            Self::Speech => MsgKey::ErrHudSpeech,
            Self::Action => MsgKey::ErrHudAction,
        }
    }

    pub fn message(self, locale: Locale) -> &'static str {
        I18nCatalog::new(locale).text(self.msg_key())
    }

    pub fn pt_br_message(self) -> &'static str {
        self.message(Locale::PtBr)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HudState {
    #[default]
    Ready,
    Listening,
    Thinking,
    Speaking,
    Error(HudErrorKind),
    Paused,
    Editing,
    Reviewing,
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HudEvent {
    /// The session pill moved (present). Only transitions are noted, so a
    /// repeated Running present never clears Speaking/Error mid-turn.
    Base(HudState),
    SpeakingStarted,
    SpeakingStopped,
    Failed(HudErrorKind),
    Heard(String),
    Replied(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryKind {
    Heard,
    Replied,
    Error(HudErrorKind),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub kind: HistoryKind,
    /// Already redacted and truncated. Empty for errors: the localized
    /// message is resolved at render time.
    pub text: String,
}

impl HistoryEntry {
    pub fn line(&self, locale: Locale) -> String {
        match self.kind {
            HistoryKind::Error(kind) => kind.message(locale).to_string(),
            HistoryKind::Heard | HistoryKind::Replied => self.text.clone(),
        }
    }
}

/// The single speaking truth, whoever owns it (flag now, TTS queue later).
pub trait SpeakingSource {
    fn is_speaking(&self) -> bool;
}

impl SpeakingSource for AtomicBool {
    fn is_speaking(&self) -> bool {
        self.load(Ordering::Acquire)
    }
}

impl SpeakingSource for Arc<AtomicBool> {
    fn is_speaking(&self) -> bool {
        self.load(Ordering::Acquire)
    }
}

impl<F: Fn() -> bool> SpeakingSource for F {
    fn is_speaking(&self) -> bool {
        self()
    }
}

/// Shared speaking flag: set by playback/TTS start, cleared by its waiter.
#[derive(Clone, Default)]
pub struct SpeakingFlag(Arc<AtomicBool>);

impl SpeakingFlag {
    pub fn set(&self, speaking: bool) -> bool {
        self.0.swap(speaking, Ordering::AcqRel) != speaking
    }

    pub fn is_speaking(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

}

impl SpeakingSource for SpeakingFlag {
    fn is_speaking(&self) -> bool {
        SpeakingFlag::is_speaking(self)
    }
}

impl std::fmt::Debug for SpeakingFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SpeakingFlag")
            .field(&self.is_speaking())
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct HudMachine {
    state: HudState,
    /// Where Speaking/Error returns to when it ends without a new base.
    resume: HudState,
    history: VecDeque<HistoryEntry>,
}

impl HudMachine {
    pub fn state(&self) -> HudState {
        self.state
    }

    pub fn history(&self) -> &VecDeque<HistoryEntry> {
        &self.history
    }

    pub fn last_history_line(&self, locale: Locale) -> Option<String> {
        self.history.back().map(|entry| entry.line(locale))
    }

    /// Read the one speaking source; never a local counter.
    pub fn sync_speaking(&mut self, source: &dyn SpeakingSource) -> bool {
        self.apply(if source.is_speaking() {
            HudEvent::SpeakingStarted
        } else {
            HudEvent::SpeakingStopped
        })
    }

    /// Pill to render for a session pill: Reviewing/Editing/Terminated win,
    /// then Error, then Speaking, then the session pill itself. Error and
    /// Speaking therefore stay visible over Paused/Ready, which is where
    /// `pause_with_error` and a spoken reply land.
    pub fn effective_pill(&self, base: &PillState) -> PillState {
        match base {
            PillState::Reviewing(_) | PillState::Editing | PillState::Terminated => base.clone(),
            _ => match self.state {
                HudState::Error(kind) => PillState::Error(kind),
                HudState::Speaking => PillState::Speaking,
                _ => base.clone(),
            },
        }
    }

    fn push_history(&mut self, kind: HistoryKind, text: &str) {
        let text = match kind {
            HistoryKind::Error(_) => String::new(),
            _ => truncate(&redact_secrets(text)),
        };
        if !matches!(kind, HistoryKind::Error(_)) && text.is_empty() {
            return;
        }
        // A brain retry loop must not flood the short history with one error.
        if self
            .history
            .back()
            .is_some_and(|last| last.kind == kind && last.text == text)
        {
            return;
        }
        if self.history.len() == HISTORY_CAPACITY {
            self.history.pop_front();
        }
        self.history.push_back(HistoryEntry { kind, text });
    }

    /// Apply one event. Returns true when the rendered HUD may have changed.
    pub fn apply(&mut self, event: HudEvent) -> bool {
        let before = (self.state, self.history.len());
        match event {
            HudEvent::Heard(text) => self.push_history(HistoryKind::Heard, &text),
            HudEvent::Replied(text) => self.push_history(HistoryKind::Replied, &text),
            HudEvent::Failed(kind) => {
                if !matches!(self.state, HudState::Error(_) | HudState::Terminated) {
                    self.resume = match self.state {
                        HudState::Speaking => self.resume,
                        other => other,
                    };
                }
                if self.state != HudState::Terminated {
                    self.state = HudState::Error(kind);
                }
                self.push_history(HistoryKind::Error(kind), "");
            }
            HudEvent::SpeakingStarted => {
                if !matches!(
                    self.state,
                    HudState::Speaking
                        | HudState::Error(_)
                        | HudState::Editing
                        | HudState::Reviewing
                        | HudState::Terminated
                ) {
                    self.resume = self.state;
                    self.state = HudState::Speaking;
                }
            }
            HudEvent::SpeakingStopped => {
                if self.state == HudState::Speaking {
                    self.state = self.resume;
                }
            }
            HudEvent::Base(base) => self.note_base(base),
        }
        before != (self.state, self.history.len())
    }

    fn note_base(&mut self, base: HudState) {
        self.note_base_recovery(base, true);
    }

    fn note_base_recovery(&mut self, base: HudState, recovery: bool) {
        match base {
            // A new turn (Listening/Thinking) is the recovery path: it
            // clears a sticky Error and barges in over Speaking. A settle
            // (Running -> Listening/Ready, same generation) is not: TTS is
            // still speaking and an error must stay readable.
            HudState::Listening | HudState::Thinking
                if recovery || !matches!(self.state, HudState::Speaking | HudState::Error(_)) =>
            {
                self.state = base;
                self.resume = base;
            }
            HudState::Listening | HudState::Thinking => {
                self.resume = base;
            }
            HudState::Terminated => {
                self.state = HudState::Terminated;
                self.resume = HudState::Ready;
            }
            // Paused/Ready/Editing/Reviewing keep an Error/Speaking overlay:
            // pause_with_error lands on Paused and a reply is spoken while
            // Paused, so clearing here would hide exactly those states.
            HudState::Ready | HudState::Paused | HudState::Editing | HudState::Reviewing => {
                if matches!(self.state, HudState::Speaking | HudState::Error(_)) {
                    self.resume = base;
                } else {
                    self.state = base;
                    self.resume = base;
                }
            }
            HudState::Speaking | HudState::Error(_) => {}
        }
    }

    /// Note a presented session pill. `thinking` is the Phase cue, which
    /// refines Running into Pensando without a second pill state.
    pub fn note_pill(&mut self, pill: &PillState, thinking: bool) -> bool {
        self.note_pill_transition(pill, thinking, true)
    }

    pub fn note_pill_transition(
        &mut self,
        pill: &PillState,
        thinking: bool,
        recovery: bool,
    ) -> bool {
        let base = match pill {
            PillState::Ready | PillState::Working => HudState::Ready,
            PillState::Listening => HudState::Listening,
            PillState::Running if thinking => HudState::Thinking,
            PillState::Running => HudState::Thinking,
            PillState::Speaking => return self.apply(HudEvent::SpeakingStarted),
            PillState::Error(kind) => return self.apply(HudEvent::Failed(*kind)),
            PillState::Paused => HudState::Paused,
            PillState::Editing => HudState::Editing,
            PillState::Reviewing(_) => HudState::Reviewing,
            PillState::Terminated => HudState::Terminated,
        };
        let before = self.state;
        self.note_base_recovery(base, recovery);
        before != self.state
    }
}

fn truncate(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= HISTORY_TEXT_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(HISTORY_TEXT_CHARS - 3).collect();
    out.push_str("...");
    out
}

const SECRET_PREFIXES: [&str; 10] = [
    "sk-",
    "sk_live_",
    "sk_test_",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
    "AKIA",
];

const SECRET_KEYS: [&str; 16] = [
    "password",
    "passwd",
    "senha",
    "secret",
    "api_key",
    "apikey",
    "api-key",
    "token",
    "access_token",
    "auth_token",
    "refresh_token",
    "authorization",
    "auth",
    "private_key",
    "client_secret",
    "cookie",
];

fn is_secret_token(token: &str) -> bool {
    let core =
        token.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
    if SECRET_PREFIXES
        .iter()
        .any(|prefix| core.starts_with(prefix))
    {
        return true;
    }
    // JWT: three base64url segments, header starts with eyJ.
    if core.starts_with("eyJ") && core.matches('.').count() == 2 {
        return true;
    }
    // Long opaque credential-looking token (mixed letters and digits).
    core.len() >= 32
        && core
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '='))
        && core.chars().any(|c| c.is_ascii_digit())
        && core.chars().any(|c| c.is_ascii_alphabetic())
}

/// Redact secrets before text reaches the pill history. Conservative and
/// local: known key prefixes, `Bearer ...`, `key=value` / `key: value` for
/// sensitive keys, URL userinfo, JWTs and long opaque tokens.
pub fn redact_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut redact_next = false;
    let mut pending_key = false;
    for token in text.split_inclusive(char::is_whitespace) {
        let (word, space) = match token.find(char::is_whitespace) {
            Some(at) => token.split_at(at),
            None => (token, ""),
        };
        if word.is_empty() {
            out.push_str(space);
            continue;
        }
        if redact_next {
            out.push_str(REDACTED);
            out.push_str(space);
            // "Authorization: Bearer <token>" redacts the token too.
            redact_next = word.eq_ignore_ascii_case("bearer");
            continue;
        }
        if pending_key {
            pending_key = false;
            if matches!(word, "=" | ":") {
                out.push_str(word);
                out.push_str(space);
                redact_next = true;
                continue;
            }
            out.push_str(REDACTED);
            out.push_str(space);
            continue;
        }
        if SECRET_KEYS.contains(&word.to_ascii_lowercase().as_str()) {
            out.push_str(word);
            out.push_str(space);
            pending_key = true;
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" {
            out.push_str(word);
            out.push_str(space);
            redact_next = true;
            continue;
        }
        // scheme://user:pass@host
        if let Some(scheme_end) = word.find("://")
            && let Some(at) = word[scheme_end + 3..].find('@')
            && word[scheme_end + 3..scheme_end + 3 + at].contains(':')
        {
            out.push_str(&word[..scheme_end + 3]);
            out.push_str(REDACTED);
            out.push_str(&word[scheme_end + 3 + at..]);
            out.push_str(space);
            continue;
        }
        // key=value / key: value (value may be the next token)
        let key_value = word.split_once(['=', ':']).filter(|(key, _)| {
            SECRET_KEYS.contains(
                &key.trim_matches(|c: char| matches!(c, '"' | '\''))
                    .to_ascii_lowercase()
                    .as_str(),
            )
        });
        if let Some((key, value)) = key_value {
            let sep = &word[key.len()..key.len() + 1];
            out.push_str(key);
            out.push_str(sep);
            if value.is_empty() {
                redact_next = true;
            } else {
                out.push_str(REDACTED);
            }
            out.push_str(space);
            continue;
        }
        if is_secret_token(word) {
            out.push_str(REDACTED);
        } else {
            out.push_str(word);
        }
        out.push_str(space);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(events: &[HudEvent]) -> HudMachine {
        let mut machine = HudMachine::default();
        for event in events {
            machine.apply(event.clone());
        }
        machine
    }

    #[test]
    fn happy_path_listening_thinking_speaking_ready() {
        let mut m = HudMachine::default();
        assert_eq!(m.state(), HudState::Ready);
        m.apply(HudEvent::Base(HudState::Listening));
        assert_eq!(m.state(), HudState::Listening);
        m.apply(HudEvent::Base(HudState::Thinking));
        assert_eq!(m.state(), HudState::Thinking);
        m.apply(HudEvent::SpeakingStarted);
        assert_eq!(m.state(), HudState::Speaking);
        assert_eq!(m.effective_pill(&PillState::Running), PillState::Speaking);
        m.apply(HudEvent::SpeakingStopped);
        assert_eq!(m.state(), HudState::Thinking);
        m.apply(HudEvent::Base(HudState::Ready));
        assert_eq!(m.state(), HudState::Ready);
    }

    #[test]
    fn speaking_survives_pause_and_stops_back_to_paused() {
        // interrupt(Paused) speaks the partial reply after presenting Paused.
        let m = machine(&[
            HudEvent::Base(HudState::Thinking),
            HudEvent::Base(HudState::Paused),
            HudEvent::SpeakingStarted,
        ]);
        assert_eq!(m.effective_pill(&PillState::Paused), PillState::Speaking);
        let mut m = m;
        m.apply(HudEvent::SpeakingStopped);
        assert_eq!(m.state(), HudState::Paused);
    }

    #[test]
    fn barge_in_listening_clears_speaking_and_error() {
        let mut m = machine(&[
            HudEvent::Base(HudState::Thinking),
            HudEvent::SpeakingStarted,
            HudEvent::Base(HudState::Listening),
        ]);
        assert_eq!(m.state(), HudState::Listening);
        m.apply(HudEvent::SpeakingStopped);
        assert_eq!(m.state(), HudState::Listening);
        m.apply(HudEvent::Failed(HudErrorKind::Speech));
        assert_eq!(m.state(), HudState::Error(HudErrorKind::Speech));
        m.apply(HudEvent::Base(HudState::Listening));
        assert_eq!(m.state(), HudState::Listening);
    }

    #[test]
    fn error_is_sticky_over_paused_and_ready_until_new_turn() {
        for kind in [
            HudErrorKind::Brain,
            HudErrorKind::Speech,
            HudErrorKind::Action,
        ] {
            let mut m = machine(&[HudEvent::Base(HudState::Thinking), HudEvent::Failed(kind)]);
            // pause_with_error lands on Paused; STT failure lands on Ready.
            m.apply(HudEvent::Base(HudState::Paused));
            assert_eq!(m.effective_pill(&PillState::Paused), PillState::Error(kind));
            m.apply(HudEvent::Base(HudState::Ready));
            assert_eq!(m.effective_pill(&PillState::Ready), PillState::Error(kind));
            // Speaking never covers an error.
            m.apply(HudEvent::SpeakingStarted);
            assert_eq!(m.state(), HudState::Error(kind));
            m.apply(HudEvent::Base(HudState::Thinking));
            assert_eq!(m.state(), HudState::Thinking);
        }
    }

    #[test]
    fn settle_keeps_speaking_and_error_barge_in_clears() {
        let mut m = machine(&[
            HudEvent::Base(HudState::Thinking),
            HudEvent::SpeakingStarted,
        ]);
        // finish_hud settle: Running -> Listening, same generation.
        m.note_pill_transition(&PillState::Listening, false, false);
        assert_eq!(m.state(), HudState::Speaking);
        m.apply(HudEvent::SpeakingStopped);
        assert_eq!(m.state(), HudState::Listening);
        // Barge-in: generation changed, recovery transition.
        m.apply(HudEvent::SpeakingStarted);
        m.note_pill_transition(&PillState::Listening, false, true);
        assert_eq!(m.state(), HudState::Listening);
    }

    #[test]
    fn reviewing_editing_terminated_win_over_overlays() {
        let mut m = machine(&[HudEvent::Failed(HudErrorKind::Action)]);
        assert_eq!(m.effective_pill(&PillState::Editing), PillState::Editing);
        m.apply(HudEvent::Base(HudState::Terminated));
        assert_eq!(m.state(), HudState::Terminated);
        m.apply(HudEvent::Failed(HudErrorKind::Brain));
        assert_eq!(m.state(), HudState::Terminated);
        m.apply(HudEvent::SpeakingStarted);
        assert_eq!(m.state(), HudState::Terminated);
    }

    #[test]
    fn pt_br_error_messages_are_the_three_real_paths() {
        assert_eq!(
            HudErrorKind::Brain.pt_br_message(),
            "Cérebro falhou. Tenta de novo"
        );
        assert_eq!(
            HudErrorKind::Speech.pt_br_message(),
            "Não ouvi bem. Tenta de novo"
        );
        assert_eq!(
            HudErrorKind::Action.pt_br_message(),
            "Ação negada ou falhou"
        );
    }

    #[test]
    fn history_is_short_redacted_and_deduped() {
        let mut m = HudMachine::default();
        for i in 0..8 {
            m.apply(HudEvent::Heard(format!("comando {i}")));
        }
        assert_eq!(m.history().len(), HISTORY_CAPACITY);
        assert_eq!(m.history().front().unwrap().text, "comando 3");
        m.apply(HudEvent::Failed(HudErrorKind::Brain));
        m.apply(HudEvent::Failed(HudErrorKind::Brain));
        assert_eq!(m.history().len(), HISTORY_CAPACITY);
        assert_eq!(
            m.last_history_line(Locale::PtBr).unwrap(),
            "Cérebro falhou. Tenta de novo"
        );
    }

    #[test]
    fn redaction_covers_keys_bearer_url_jwt_and_long_tokens() {
        let cases = [
            ("usa sk-proj1234567890abcdef agora", "usa [redigido] agora"),
            ("token=abc123 fim", "token=[redigido] fim"),
            ("senha: hunter2 fim", "senha: [redigido] fim"),
            (
                "Authorization: Bearer abc.def",
                "Authorization: [redigido] [redigido]",
            ),
            (
                "abre https://user:pass@example.com/x",
                "abre https://[redigido]@example.com/x",
            ),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature aqui",
                "jwt [redigido] aqui",
            ),
            ("ghp_1234567890abcdef", "[redigido]"),
            ("api_key = xyz", "api_key = [redigido]"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_secrets(input), expected, "{input}");
        }
        assert_eq!(
            redact_secrets("abre o navegador e clica em salvar"),
            "abre o navegador e clica em salvar"
        );
    }

    #[test]
    fn sync_speaking_reads_the_single_flag() {
        let flag = SpeakingFlag::default();
        let mut m = machine(&[HudEvent::Base(HudState::Thinking)]);
        assert!(!m.sync_speaking(&flag));
        assert!(flag.set(true));
        assert!(!flag.set(true));
        assert!(m.sync_speaking(&flag));
        assert_eq!(m.state(), HudState::Speaking);
        flag.set(false);
        assert!(m.sync_speaking(&flag));
        assert_eq!(m.state(), HudState::Thinking);
        // A queue-shaped closure is the same source interface.
        let queue_is_speaking = || true;
        assert!(m.sync_speaking(&queue_is_speaking));
        assert_eq!(m.state(), HudState::Speaking);
    }

    #[test]
    fn history_text_is_truncated() {
        let mut m = HudMachine::default();
        m.apply(HudEvent::Replied("a ".repeat(200)));
        let text = &m.history().back().unwrap().text;
        assert!(text.chars().count() <= HISTORY_TEXT_CHARS);
        assert!(text.ends_with("..."));
    }
}
