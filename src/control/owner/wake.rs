//! Wake phrase state for continuous voice input.
//!
//! With `wake_enabled`, transcripts are ignored until the configured wake
//! word is heard. Commands are then accepted until a goodbye phrase puts the
//! gate back to sleep. The wake word may carry the command itself
//! ("DeskDive, open Safari"). Names are compared after folding common ASR
//! spellings, with a small edit tolerance after a greeting.

const HELLO: &[&str] = &[
    "hey", "hei", "hej", "he", "hi", "hai", "ey", "hallo", "hello", "hell", "ok", "okay", "oi",
    "ola", "opa", "eai", "alo",
];
const BYE: &[&str] = &[
    "tschüss", "tschüß", "tschüs", "tschuess", "tschues", "tschuss", "tschus", "tschau", "ciao",
    "bye", "goodbye", "baba",
];

#[derive(Debug, Default)]
pub(super) struct WakeGate {
    enabled: bool,
    awake: bool,
    words: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Heard {
    /// Pass this text on as a command.
    Command(String),
    /// The wake phrase alone: now listening for commands.
    Woke,
    /// The goodbye phrase: back to sleep.
    Slept,
    /// Asleep and no wake phrase: drop the transcript.
    Ignored,
}

impl WakeGate {
    pub(super) fn new(enabled: bool, words: &[String]) -> Self {
        Self {
            enabled,
            awake: false,
            words: words.to_vec(),
        }
    }

    #[cfg(test)]
    pub(super) fn sleeping(&self) -> bool {
        self.enabled && !self.awake
    }

    pub(super) fn hear(&mut self, text: &str) -> Heard {
        if !self.enabled {
            return Heard::Command(text.to_string());
        }
        let tokens: Vec<&str> = text.split_whitespace().collect();
        let words: Vec<String> = tokens.iter().map(|t| normalize(t)).collect();
        if find_phrase(&words, BYE, &self.words).is_some() {
            self.awake = false;
            return Heard::Slept;
        }
        if let Some(end) = find_phrase(&words, HELLO, &self.words) {
            self.awake = true;
            let rest = tokens[end..].join(" ");
            let rest = rest
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .trim();
            return if rest.is_empty() {
                Heard::Woke
            } else {
                Heard::Command(rest.to_string())
            };
        }
        if let Some(rest) = strip(&self.words, text) {
            self.awake = true;
            return if rest.is_empty() {
                Heard::Woke
            } else {
                Heard::Command(rest.to_string())
            };
        }
        // No greeting: a leading near-miss of the name still wakes. Whisper
        // pt hears "deskdive" as e.g. "edskdive"; the edit tolerance in
        // is_name keeps real words like "desculpe" (distance 3) asleep.
        if let Some(end) = leading_name(&words, &self.words) {
            self.awake = true;
            let rest = tokens[end..].join(" ");
            let rest = rest
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .trim();
            return if rest.is_empty() {
                Heard::Woke
            } else {
                Heard::Command(rest.to_string())
            };
        }
        if self.awake {
            Heard::Command(text.to_string())
        } else {
            Heard::Ignored
        }
    }

    /// Wake on a partial (mid-utterance snapshot) transcript. Only the
    /// sleeping->awake transition happens here: no command is produced
    /// and no goodbye is honoured, so a truncated snapshot can open the
    /// gate early but can never execute or close it. The committed final
    /// still goes through `hear`. Deliberately stricter than `hear`: no
    /// fuzzy leading name, because a truncated snapshot of "Escreve isso"
    /// transcribes as "Descreve isso", within edit distance 2 of the wake
    /// word (frente-6 battery FP). A near-miss partial simply waits for
    /// the fuzzy final.
    pub(super) fn hear_partial(&mut self, text: &str) -> bool {
        if !self.enabled || self.awake {
            return false;
        }
        let tokens: Vec<&str> = text.split_whitespace().collect();
        let words: Vec<String> = tokens.iter().map(|t| normalize(t)).collect();
        let matched =
            find_phrase(&words, HELLO, &self.words).is_some() || strip(&self.words, text).is_some();
        // Two-token exact name ("Desk Dive, ...") as in find_phrase.
        let matched = matched
            || (words.len() >= 2
                && self
                    .words
                    .iter()
                    .any(|name| format!("{}{}", words[0], words[1]) == normalize(name)));
        if matched {
            self.awake = true;
        }
        matched
    }
}

/// Index just past the name, if a greeting is directly followed by it.
fn find_phrase(words: &[String], greetings: &[&str], names: &[String]) -> Option<usize> {
    for i in 0..words.len() {
        if !greetings.contains(&words[i].as_str()) {
            continue;
        }
        let Some(one) = words.get(i + 1) else {
            continue;
        };
        for name in names {
            let name = fold(&normalize(name));
            if name.is_empty() {
                continue;
            }
            if is_name(one, &name) {
                return Some(i + 2);
            }
            if let Some(two) = words.get(i + 2)
                && is_name(&format!("{one}{two}"), &name)
            {
                return Some(i + 3);
            }
        }
    }
    None
}

/// Index just past a leading fuzzy name (one or two tokens), if present.
fn leading_name(words: &[String], names: &[String]) -> Option<usize> {
    let one = words.first()?;
    if one.chars().count() < 6 {
        return None;
    }
    for name in names {
        let name = fold(&normalize(name));
        // Short names fold onto real words ("Diver" -> "Dive"); only long
        // names get fuzzy leading matching.
        if name.chars().count() < 6 {
            continue;
        }
        if is_name(one, &name) {
            return Some(1);
        }
        if let Some(two) = words.get(1)
            && is_name(&format!("{one}{two}"), &name)
        {
            return Some(2);
        }
    }
    None
}

/// Strip a leading wake word, exact match only. Returns the rest.
pub(super) fn strip<'a>(words: &[String], text: &'a str) -> Option<&'a str> {
    let text = text.trim_start();
    let separator = |c: char| c.is_whitespace() || ",:，：!！".contains(c);
    words
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .filter_map(|word| {
            let prefix = text.get(..word.len())?;
            let rest = &text[word.len()..];
            (prefix.eq_ignore_ascii_case(word)
                && (!word.is_ascii() || rest.starts_with(separator) || rest.is_empty()))
            .then(|| rest.trim_start_matches(separator))
        })
        .min_by_key(|s| s.len())
}

fn normalize(token: &str) -> String {
    token
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            other => other,
        })
        .collect()
}

/// Fold spellings of the same sound to one form, so a transcript such as
/// "Kai Deif" or "Skaidaiv" still matches the name "Skydive".
fn fold(word: &str) -> String {
    let mut w = word
        .replace("sch", "s")
        .replace("ey", "ai")
        .replace("ei", "ai")
        .replace('y', "ai")
        .replace('c', "k")
        .replace(['v', 'w'], "f");
    while w.ends_with('e') || w.ends_with('r') {
        w.pop();
    }
    match w.strip_prefix('s') {
        Some(rest) if rest.chars().count() >= 4 => rest.to_string(),
        _ => w,
    }
}

/// One edit of tolerance, two for longer names.
fn is_name(word: &str, name: &str) -> bool {
    let w = fold(word);
    let allowed = if name.chars().count() >= 7 { 2 } else { 1 };
    w.chars().count().abs_diff(name.chars().count()) <= allowed && distance(&w, name) <= allowed
}

fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> WakeGate {
        WakeGate::new(true, &["Skydive".into()])
    }

    #[test]
    fn disabled_gate_passes_everything() {
        let mut g = WakeGate::new(false, &[]);
        assert_eq!(
            g.hear("öffne Safari"),
            Heard::Command("öffne Safari".into())
        );
        assert!(!g.sleeping());
    }

    #[test]
    fn asleep_ignores_plain_speech() {
        let mut g = gate();
        assert!(g.sleeping());
        assert_eq!(g.hear("Schick die Nachricht an alle."), Heard::Ignored);
        assert!(g.sleeping());
    }

    #[test]
    fn wake_phrase_alone_wakes_and_stays_awake() {
        let mut g = gate();
        assert_eq!(g.hear("Hey Skydive!"), Heard::Woke);
        assert!(!g.sleeping());
        assert_eq!(
            g.hear("Öffne Safari."),
            Heard::Command("Öffne Safari.".into())
        );
    }

    #[test]
    fn wake_phrase_with_command_strips_the_phrase() {
        let mut g = gate();
        assert_eq!(
            g.hear("Hey, Skydive, kreise die Uhr ein."),
            Heard::Command("kreise die Uhr ein.".into())
        );
        assert_eq!(
            g.hear("Hey Sky Dive öffne Mail"),
            Heard::Command("öffne Mail".into())
        );
    }

    #[test]
    fn whisper_spellings_are_recognised() {
        for t in [
            "Hey Skydeif.",
            "Hei Skaidaiv",
            "Hallo Skydiver",
            "Okay, Skydive.",
        ] {
            let mut g = gate();
            assert_eq!(g.hear(t), Heard::Woke, "{t}");
        }
    }

    #[test]
    fn goodbye_puts_it_to_sleep() {
        let mut g = gate();
        g.hear("Hey Skydive");
        assert_eq!(g.hear("Tschüss Skydive."), Heard::Slept);
        assert!(g.sleeping());
        assert_eq!(g.hear("Öffne Safari."), Heard::Ignored);
        g.hear("Hey Skydive");
        assert_eq!(g.hear("Ciao, Sky Dive!"), Heard::Slept);
        g.hear("Hey Skydive");
        assert_eq!(g.hear("Tschüss Kai Deif."), Heard::Slept);
    }

    #[test]
    fn name_without_greeting_is_an_exact_prefix_only() {
        let mut g = gate();
        assert_eq!(g.hear("Diver in the room"), Heard::Ignored);
        assert_eq!(
            g.hear("Skydive, open Safari."),
            Heard::Command("open Safari.".into())
        );
        assert!(!g.sleeping());
    }

    #[test]
    fn portuguese_wake_phrases() {
        let mut g = WakeGate::new(true, &["deskdive".into()]);
        assert_eq!(g.hear("Oi, DeskDive."), Heard::Woke);
        assert_eq!(
            g.hear("Olá DeskDive, abre a calculadora"),
            Heard::Command("abre a calculadora".into())
        );
        // Whisper pt near-misses wake; the real word "desculpe" does not.
        let mut g = WakeGate::new(true, &["deskdive".into()]);
        assert_eq!(
            g.hear("edskdive, responde oi"),
            Heard::Command("responde oi".into())
        );
        let mut g = WakeGate::new(true, &["deskdive".into()]);
        assert_eq!(g.hear("Desculpe."), Heard::Ignored);
        assert_eq!(g.hear("Oi, desculpe!"), Heard::Ignored);
        assert!(g.sleeping());
    }

    #[test]
    fn partial_snapshot_wakes_but_never_executes_or_sleeps() {
        let mut g = WakeGate::new(true, &["deskdive".into()]);
        assert!(!g.hear_partial("Desculpe, abre"));
        // Truncated-snapshot false friend: fuzzy would match, partial must not.
        assert!(!g.hear_partial("Descreve isso aqui para..."));
        assert!(!g.hear_partial("edskdive, responde"));
        assert!(g.sleeping());
        // Truncated mid-command snapshot still opens the gate.
        assert!(g.hear_partial("DeskDive, abri..."));
        assert!(!g.sleeping());
        // Already awake: no-op, and a partial goodbye cannot close it.
        assert!(!g.hear_partial("Ciao DeskDive"));
        assert!(!g.sleeping());
        // The committed final is what produces the command.
        assert_eq!(
            g.hear("DeskDive, abre o navegador"),
            Heard::Command("abre o navegador".into())
        );
    }

    #[test]
    fn name_without_greeting_or_other_words_do_not_wake() {
        let mut g = gate();
        assert_eq!(g.hear("Hey, wie geht es dir?"), Heard::Ignored);
        assert_eq!(g.hear("Hey Skype, ruf an"), Heard::Ignored);
        assert_eq!(g.hear("Hey Daniel, schau mal."), Heard::Ignored);
        assert!(g.sleeping());
    }
}
