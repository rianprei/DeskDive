//! TTS por sentença, handle de fala que para de verdade, barge-in,
//! comandos pt de parar e anti-eco. Só std.
//!
//! Fluxo pretendido no DeskDive:
//!   reply streaming ──push(chunk)──▶ SentenceSegmenter ──sentença──▶ SpeechQueue
//!   SpeechQueue: 1 thread, 1 Child por sentença (Piper|player), handle
//!   compartilhado p/ kill imediato + limpar pendentes (generation counter).
//!   Mic/STT durante a fala ──▶ BargeInGate::on_transcript()
//!     - eco do próprio TTS        → IgnoreEcho   (não vira comando)
//!     - "para/cancela/chega" (pt)  → Stop         (mata o Child na hora)
//!     - wake word                  → InterruptAndListen (mata + escuta o resto)
//!     - qualquer outra fala        → Ducked       (mic em gate durante o TTS;
//!                                                  só wake/stop atravessam)
//!   Fora da fala (e após a cauda anti-eco) → PassThrough normal.
//!
//! Integração DeskDive (frente 4): o Child roda no próprio process group
//! (std, unix) e o stop mata o GRUPO — provado no PC que matar só o `sh`
//! de `exec piper | paplay` deixa piper+player órfãos falando.

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Normalização pt (minúsculas, sem acento, sem pontuação)
// ---------------------------------------------------------------------------

pub fn normalize_pt(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let c = ch.to_lowercase().next().unwrap_or(ch);
        let c = match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            other => other,
        };
        if c.is_alphanumeric() || c.is_whitespace() {
            out.push(c);
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokens(text: &str) -> Vec<String> {
    normalize_pt(text)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------------
// Segmentador de sentenças em streaming
// ---------------------------------------------------------------------------

const ABBREV: &[&str] = &[
    "sr", "sra", "dr", "dra", "prof", "profa", "etc", "ex", "obs", "av", "pag", "pág", "n", "no",
    "vol", "cap", "fig", "aprox", "min", "max", "máx", "min.", "st", "sta",
];
/// Sem terminador até aqui, corta na última vírgula/ponto-e-vírgula/espaço
/// para a voz não esperar um parágrafo inteiro.
const MAX_BUFFER_CHARS: usize = 180;

#[derive(Default)]
pub struct SentenceSegmenter {
    buf: String,
}

impl SentenceSegmenter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Alimenta um chunk do streaming; devolve as sentenças já completas
    /// (prontas pra falar ANTES do fim do turno).
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        while let Some(end) = self.sentence_end() {
            let sentence: String = self.buf.drain(..end).collect();
            let sentence = sentence.trim().to_string();
            if !sentence.is_empty() {
                out.push(sentence);
            }
        }
        // Buffer longo sem terminador: corta num ponto respirável.
        while self.buf.chars().count() > MAX_BUFFER_CHARS {
            match self.soft_cut() {
                Some(end) => {
                    let part: String = self.buf.drain(..end).collect();
                    let part = part.trim().to_string();
                    if !part.is_empty() {
                        out.push(part);
                    }
                }
                None => break,
            }
        }
        out
    }

    /// Fim do turno: devolve o resto (se houver) como última sentença.
    pub fn flush(&mut self) -> Option<String> {
        let rest = self.buf.trim().to_string();
        self.buf.clear();
        if rest.is_empty() { None } else { Some(rest) }
    }

    /// Índice (byte) logo após o fim da primeira sentença completa, se houver.
    /// Não decide com o terminador no fim do buffer (pode vir "3." + "14"),
    /// exceto terminadores inequívocos seguidos de fechamento — quem chama
    /// usa flush() no fim do turno.
    fn sentence_end(&self) -> Option<usize> {
        let chars: Vec<(usize, char)> = self.buf.char_indices().collect();
        for (i, &(byte, c)) in chars.iter().enumerate() {
            if !matches!(c, '.' | '!' | '?' | '…') {
                continue;
            }
            // Reticências "..." contam como um terminador só.
            if c == '.' && i + 1 < chars.len() && chars[i + 1].1 == '.' {
                continue;
            }
            // Decimal: dígito '.' dígito (3.14) não é fim.
            if c == '.'
                && i > 0
                && chars[i - 1].1.is_ascii_digit()
                && chars
                    .get(i + 1)
                    .is_some_and(|&(_, next)| next.is_ascii_digit())
            {
                continue;
            }
            // Abreviação pt: palavra antes do '.' está na lista.
            if c == '.' {
                let before: String = self.buf[..byte]
                    .chars()
                    .rev()
                    .take_while(|ch| ch.is_alphabetic())
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                if ABBREV.contains(&before.to_lowercase().as_str()) {
                    continue;
                }
                // Inicial de nome: "J. Silva" — 1 letra maiúscula antes.
                let mut it = before.chars();
                if before.chars().count() == 1 && it.next().is_some_and(|ch| ch.is_uppercase()) {
                    continue;
                }
            }
            // Consome fechamentos: aspas, parênteses, colchetes.
            let mut j = i + 1;
            while j < chars.len() && matches!(chars[j].1, '"' | '\'' | '”' | ')' | ']' | '}') {
                j += 1;
            }
            // Precisa de um próximo caractere para decidir: espaço/quebra
            // confirmam o fim; letra colada ("exemplo.com") não é fim.
            match chars.get(j) {
                None => return None, // espera mais chunk ou flush()
                Some(&(_, next)) if next.is_whitespace() => {
                    return Some(chars[j].0);
                }
                Some(_) => continue,
            }
        }
        // Quebra de linha dupla também fecha sentença (listas/markdown).
        if let Some(pos) = self.buf.find("\n\n")
            && pos > 0
        {
            return Some(pos);
        }
        None
    }

    fn soft_cut(&self) -> Option<usize> {
        let limit = self
            .buf
            .char_indices()
            .nth(MAX_BUFFER_CHARS)
            .map(|(b, _)| b)
            .unwrap_or(self.buf.len());
        let head = &self.buf[..limit];
        for sep in [", ", "; ", " — ", " "] {
            if let Some(pos) = head.rfind(sep)
                && pos > 40
            {
                return Some(pos + sep.len());
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Comandos pt de parar
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCommand {
    Para,
    Cancela,
    Chega,
    CalaBoca,
    Silencio,
}

/// Reconhece "para/cancela/chega" como COMANDO, sem falso-positivo com
/// "para onde vamos?" (preposição) ou "chega de chuva amanhã" (frase longa
/// fora de contexto de fala — quem chama só usa isto no gate).
/// Aceita prefixo wake ("deskdive, para") e sufixos curtos ("para aí",
/// "para por favor", "cancela isso", "chega disso").
pub fn detect_stop_command(transcript: &str, wake_words: &[&str]) -> Option<StopCommand> {
    let mut toks = tokens(transcript);
    // Remove wake word do início ("deskdive para" → "para").
    for wake in wake_words {
        let wt = tokens(wake);
        if !wt.is_empty() && toks.len() > wt.len() && toks[..wt.len()] == wt[..] {
            toks.drain(..wt.len());
            break;
        }
    }
    if toks.is_empty() || toks.len() > 5 {
        return None;
    }
    let joined = toks.join(" ");
    let first = toks[0].as_str();
    let rest_ok = |allowed: &[&str]| toks[1..].iter().all(|t| allowed.contains(&t.as_str()));
    match first {
        "para" | "pare" | "parar" => {
            // "para onde/quem/que..." é preposição, não comando.
            if rest_ok(&["ai", "agora", "por", "favor", "isso", "de", "falar", "ja"]) {
                Some(StopCommand::Para)
            } else {
                None
            }
        }
        "cancela" | "cancelar" | "cancele" => {
            if rest_ok(&["isso", "ai", "agora", "por", "favor", "tudo"]) {
                Some(StopCommand::Cancela)
            } else {
                None
            }
        }
        "chega" => {
            if rest_ok(&["disso", "ai", "agora", "ja", "por", "favor"]) {
                Some(StopCommand::Chega)
            } else {
                None
            }
        }
        "cala" if joined.starts_with("cala a boca") || joined == "cala boca" => {
            Some(StopCommand::CalaBoca)
        }
        "silencio" | "quieto" | "quieta" => Some(StopCommand::Silencio),
        "stop" => Some(StopCommand::Para),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Anti-eco: o mic ouvindo a própria voz do TTS
// ---------------------------------------------------------------------------

/// Janela após o fim da fala em que transcrições ainda são suspeitas de eco
/// (reverberação + latência do STT).
pub const ECHO_TAIL: Duration = Duration::from_millis(1500);
/// Cauda do gate do mic após parar de falar (ducking release).
pub const MIC_GATE_TAIL: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct EchoGuard {
    /// (sentença normalizada, quando terminou de ser falada; None = falando)
    spoken: Vec<(Vec<String>, Option<Instant>)>,
}

impl EchoGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note_speaking(&mut self, sentence: &str) {
        self.spoken.push((tokens(sentence), None));
        if self.spoken.len() > 8 {
            self.spoken.remove(0);
        }
    }

    pub fn note_finished(&mut self, now: Instant) {
        for (_, finished) in self.spoken.iter_mut() {
            if finished.is_none() {
                *finished = Some(now);
            }
        }
        self.spoken
            .retain(|(_, f)| f.is_none_or(|t| now.duration_since(t) < ECHO_TAIL));
    }

    /// true se a transcrição é (provavelmente) o eco de algo que o TTS
    /// está falando ou acabou de falar: contenção de tokens ≥ 60% da
    /// transcrição dentro de uma sentença falada recente.
    pub fn is_echo(&self, transcript: &str, now: Instant) -> bool {
        let heard = tokens(transcript);
        if heard.is_empty() {
            return false;
        }
        self.spoken.iter().any(|(said, finished)| {
            let fresh = finished.is_none_or(|t| now.duration_since(t) < ECHO_TAIL);
            if !fresh || said.is_empty() {
                return false;
            }
            let hits = heard.iter().filter(|h| said.contains(h)).count();
            // Eco parcial do STT: maioria dos tokens ouvidos veio da fala.
            hits * 5 >= heard.len() * 3 && hits >= 2.min(heard.len())
        })
    }
}

// ---------------------------------------------------------------------------
// Fila de fala com handle (kill de verdade)
// ---------------------------------------------------------------------------

/// Constrói o comando que fala UMA sentença. O texto vai pelo stdin do
/// processo (nunca interpolado em shell). Ex. Piper no PC:
///   sh -c 'exec "$0" --model "$1" --output-raw | pw-play --rate 22050
///          --channels 1 --format s16 -' piper <modelo.onnx>
/// com o texto escrito no stdin pelo SpeechQueue.
pub type CommandBuilder = Arc<dyn Fn(&str) -> Command + Send + Sync>;

enum Msg {
    Speak { generation: u64, sentence: String },
}

/// Called on speaking transitions (true at first sentence, false when
/// the queue drains or a stop discards the rest). HUD cue wiring.
pub type SpeakingChange = Arc<dyn Fn(bool) + Send + Sync>;

#[derive(Clone)]
pub struct SpeechQueue {
    on_change: Option<SpeakingChange>,
    tx: Sender<Msg>,
    current: Arc<Mutex<Option<Child>>>,
    speaking: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    queued: Arc<AtomicU64>,
    echo: Arc<Mutex<EchoGuard>>,
    last_finished: Arc<Mutex<Option<Instant>>>,
}

impl SpeechQueue {
    pub fn spawn(builder: CommandBuilder) -> Self {
        Self::spawn_with_callback(builder, Arc::new(|_| {}))
    }

    /// Spawn reporting speaking transitions: `is_speaking()` is the
    /// source of truth, the callback mirrors it (HUD SpeakingFlag+cue).
    pub fn spawn_with_callback(builder: CommandBuilder, on_change: SpeakingChange) -> Self {
        let (tx, rx) = channel::<Msg>();
        let queue = Self {
            on_change: Some(on_change),
            tx,
            current: Arc::new(Mutex::new(None)),
            speaking: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            queued: Arc::new(AtomicU64::new(0)),
            echo: Arc::new(Mutex::new(EchoGuard::new())),
            last_finished: Arc::new(Mutex::new(None)),
        };
        let worker = queue.clone();
        std::thread::Builder::new()
            .name("deskdive-tts".into())
            .spawn(move || worker.run(rx, builder))
            .expect("thread TTS");
        queue
    }

    fn run(&self, rx: Receiver<Msg>, builder: CommandBuilder) {
        while let Ok(Msg::Speak {
            generation,
            sentence,
        }) = rx.recv()
        {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            if generation != self.generation.load(Ordering::SeqCst) {
                if self.queued.load(Ordering::SeqCst) == 0 {
                    self.set_speaking(false);
                }
                continue; // sentença de antes de um stop: descarta
            }
            self.echo.lock().unwrap().note_speaking(&sentence);
            self.set_speaking(true);
            let mut cmd = builder(&sentence);
            // Grupo próprio: stop mata pipeline inteiro (piper+player),
            // não só o sh do pipeline.
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            match cmd.spawn() {
                Ok(mut child) => {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(sentence.as_bytes());
                        let _ = stdin.write_all(b"\n");
                    } // fecha stdin: Piper sintetiza e termina
                    // Publica o handle ANTES de esperar: stop() mata daqui.
                    // Se stop() correu durante o spawn, generation mudou:
                    // mata já em vez de falar uma sentença cancelada.
                    if generation != self.generation.load(Ordering::SeqCst) {
                        kill_child(&mut child);
                    } else {
                        *self.current.lock().unwrap() = Some(child);
                        // Espera fora do lock, sondando o handle: stop()
                        // faz take()+kill()+wait() e o slot esvazia.
                        loop {
                            let done = {
                                let mut slot = self.current.lock().unwrap();
                                match slot.as_mut() {
                                    None => true, // stop() já matou/colheu
                                    Some(c) => match c.try_wait() {
                                        Ok(Some(_)) => {
                                            *slot = None;
                                            true
                                        }
                                        Ok(None) => false,
                                        Err(_) => {
                                            *slot = None;
                                            true
                                        }
                                    },
                                }
                            };
                            if done {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
                Err(_) => { /* player ausente: sentença pulada, fila segue */ }
            }
            if self.queued.load(Ordering::SeqCst) == 0 {
                self.set_speaking(false);
            }
            let now = Instant::now();
            *self.last_finished.lock().unwrap() = Some(now);
            self.echo.lock().unwrap().note_finished(now);
        }
    }

    /// Enfileira uma sentença (ordem preservada, uma de cada vez).
    pub fn speak(&self, sentence: impl Into<String>) {
        let sentence = sentence.into();
        if sentence.trim().is_empty() {
            return;
        }
        self.queued.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(Msg::Speak {
            generation: self.generation.load(Ordering::SeqCst),
            sentence,
        });
    }

    /// Para de verdade: invalida pendentes E mata o processo falando agora.
    /// Devolve true se havia fala/pendência para calar.
    pub fn stop(&self) -> bool {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let was = self.speaking.load(Ordering::SeqCst) || self.queued.load(Ordering::SeqCst) > 0;
        if let Some(mut child) = self.current.lock().unwrap().take() {
            kill_child(&mut child); // grupo inteiro; colhe: sem zumbi/órfão
        }
        was
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst)
    }

    pub fn has_pending(&self) -> bool {
        self.queued.load(Ordering::SeqCst) > 0
    }

    fn set_speaking(&self, speaking: bool) {
        if self.speaking.swap(speaking, Ordering::SeqCst) != speaking
            && let Some(on_change) = &self.on_change
        {
            on_change(speaking);
        }
    }

    /// Mic deve ficar em gate (ducking) enquanto fala + cauda curta:
    /// nesse período só wake/stop atravessam (ver BargeInGate).
    pub fn mic_gated(&self, now: Instant) -> bool {
        if self.is_speaking() {
            return true;
        }
        self.last_finished
            .lock()
            .unwrap()
            .is_some_and(|t| now.duration_since(t) < MIC_GATE_TAIL)
    }

    pub fn is_echo(&self, transcript: &str, now: Instant) -> bool {
        self.echo.lock().unwrap().is_echo(transcript, now)
    }
}

/// Mata o Child e, no unix, o process group inteiro dele (pipeline
/// piper|player): `Child::kill` sozinho mata só o `sh` e o player órfão
/// continua falando. Sem dependência nova: kill(1) com pgid negativo.
fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{}", child.id())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// Gate de barge-in
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BargeAction {
    /// Eco do próprio TTS: ignorar por completo.
    IgnoreEcho,
    /// Comando pt de parar durante a fala: já parou; não vira turno.
    Stopped(StopCommand),
    /// Wake durante a fala: já parou; escutar o comando (resto, se houver).
    InterruptAndListen { rest: String },
    /// Fala qualquer durante o TTS: mic em gate, não vira turno
    /// (anti-eco/anti-interrupção acidental). Wake ou "para" atravessam.
    Ducked,
    /// Fora da fala: fluxo normal (wake/comando como hoje).
    PassThrough,
}

pub struct BargeInGate {
    pub queue: SpeechQueue,
    pub wake_words: Vec<String>,
}

impl BargeInGate {
    pub fn new(queue: SpeechQueue, wake_words: Vec<String>) -> Self {
        Self { queue, wake_words }
    }

    /// Chamar para CADA transcrição do STT (inclusive durante a fala —
    /// é isso que liga o barge-in por voz que hoje fica desligado com wake).
    pub fn on_transcript(&self, transcript: &str, now: Instant) -> BargeAction {
        let wake_refs: Vec<&str> = self.wake_words.iter().map(String::as_str).collect();
        if !self.queue.mic_gated(now) {
            // Cauda anti-eco (1,5s) dura mais que o gate do mic (300ms):
            // transcrição tardia do eco ainda não pode virar turno.
            // Comando de parar explícito passa (fluxo normal decide).
            if detect_stop_command(transcript, &wake_refs).is_none()
                && self.queue.is_echo(transcript, now)
            {
                return BargeAction::IgnoreEcho;
            }
            return BargeAction::PassThrough;
        }
        // 1) Comando de parar atravessa o gate — mesmo se parecer eco
        //    (se o TTS falou "para", o usuário repetindo "para" manda).
        if let Some(cmd) = detect_stop_command(transcript, &wake_refs) {
            self.queue.stop();
            return BargeAction::Stopped(cmd);
        }
        // 2) Eco do próprio TTS nunca vira comando nem wake.
        if self.queue.is_echo(transcript, now) {
            return BargeAction::IgnoreEcho;
        }
        // 3) Wake durante a fala interrompe e escuta o resto.
        let heard = tokens(transcript);
        for wake in &self.wake_words {
            let wt = tokens(wake);
            if !wt.is_empty() && heard.len() >= wt.len() && heard[..wt.len()] == wt[..] {
                self.queue.stop();
                return BargeAction::InterruptAndListen {
                    rest: heard[wt.len()..].join(" "),
                };
            }
        }
        // 4) Resto: ducking — mic em gate enquanto o TTS fala.
        BargeAction::Ducked
    }

    /// Stop/mute do HUD e tecla de parar chamam isto (não só mute do mic).
    pub fn stop_from_ui(&self) -> bool {
        self.queue.stop()
    }
}

// ---------------------------------------------------------------------------
// Testes
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(chunks: &[&str]) -> Vec<String> {
        let mut s = SentenceSegmenter::new();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(s.push(c));
        }
        if let Some(rest) = s.flush() {
            out.push(rest);
        }
        out
    }

    #[test]
    fn segmenta_sentencas_em_streaming_antes_do_fim() {
        let mut s = SentenceSegmenter::new();
        // Primeira sentença sai sem esperar o turno acabar.
        assert_eq!(s.push("Oi, Rian. Agora vou "), vec!["Oi, Rian."]);
        assert_eq!(
            s.push("falar por sentença! E depois "),
            vec!["Agora vou falar por sentença!"]
        );
        assert_eq!(s.flush().as_deref(), Some("E depois"));
    }

    #[test]
    fn nao_corta_abreviacao_decimal_nem_inicial() {
        assert_eq!(
            seg(&["O Dr. Silva mediu 3.14 metros. J. Rian viu. Fim"]),
            vec!["O Dr. Silva mediu 3.14 metros.", "J. Rian viu.", "Fim"]
        );
        assert_eq!(
            seg(&["Isso é etc. e tal? Sim… talvez. "]),
            vec!["Isso é etc. e tal?", "Sim…", "talvez."]
        );
    }

    #[test]
    fn chunk_quebrado_no_meio_do_terminador() {
        // "3." + "14" não pode virar sentença; "pronto." + " Agora" pode.
        assert_eq!(
            seg(&["Vale 3.", "14 reais. ", "Pronto. ", "Agora vai."]),
            vec!["Vale 3.14 reais.", "Pronto.", "Agora vai."]
        );
    }

    #[test]
    fn buffer_longo_sem_terminador_corta_em_virgula() {
        let longa = format!("{}, {}", "palavra ".repeat(30).trim(), "outra ".repeat(30));
        let out = seg(&[&longa]);
        assert!(out.len() >= 2, "esperava corte suave: {out:?}");
        assert!(out[0].chars().count() <= MAX_BUFFER_CHARS + 10);
    }

    #[test]
    fn comandos_pt_de_parar() {
        let wake = ["deskdive"];
        for (txt, cmd) in [
            ("para", StopCommand::Para),
            ("Para aí!", StopCommand::Para),
            ("deskdive, para por favor", StopCommand::Para),
            ("cancela", StopCommand::Cancela),
            ("cancela isso", StopCommand::Cancela),
            ("chega", StopCommand::Chega),
            ("chega disso", StopCommand::Chega),
            ("cala a boca", StopCommand::CalaBoca),
            ("silêncio", StopCommand::Silencio),
        ] {
            assert_eq!(detect_stop_command(txt, &wake), Some(cmd), "{txt}");
        }
    }

    #[test]
    fn para_preposicao_nao_e_comando() {
        let wake = ["deskdive"];
        for txt in [
            "para onde vamos hoje",
            "para quem é isso",
            "chega de chuva amanhã cedo",
            "cancela a reunião de amanhã com o cliente",
            "me fala para onde fica",
        ] {
            assert_eq!(detect_stop_command(txt, &wake), None, "{txt}");
        }
    }

    #[test]
    fn eco_do_tts_e_detectado_e_fala_real_nao() {
        let mut g = EchoGuard::new();
        let now = Instant::now();
        g.note_speaking("Oi Rian, agora minha voz está melhor e fala por sentença.");
        assert!(g.is_echo("agora minha voz está melhor", now)); // eco parcial
        assert!(g.is_echo(
            "oi rian agora minha voz esta melhor e fala por sentença",
            now
        ));
        assert!(!g.is_echo("abre o navegador por favor", now));
        assert!(!g.is_echo("para", now)); // 1 token: gate trata como comando
        g.note_finished(now);
        assert!(g.is_echo("minha voz está melhor", now + Duration::from_millis(500)));
        assert!(!g.is_echo("minha voz está melhor", now + Duration::from_millis(3000)));
    }

    fn fake_player(secs: &str) -> CommandBuilder {
        let secs = secs.to_string();
        Arc::new(move |_sentence| {
            let mut c = Command::new("sleep");
            c.arg(&secs);
            c
        })
    }

    fn wait_until(mut f: impl FnMut() -> bool, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    #[test]
    fn speaking_callback_espelha_fila_sem_flicker_entre_sentencas() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let q = SpeechQueue::spawn_with_callback(
            fake_player("0.2"),
            Arc::new(move |speaking| sink.lock().unwrap().push(speaking)),
        );
        q.speak("Primeira sentença.");
        q.speak("Segunda sentença.");
        assert!(wait_until(|| q.is_speaking(), Duration::from_secs(2)));
        assert!(wait_until(|| !q.is_speaking(), Duration::from_secs(3)));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(*seen.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn stop_mata_processo_falando_e_limpa_pendentes() {
        let q = SpeechQueue::spawn(fake_player("30"));
        q.speak("Primeira sentença longa.");
        q.speak("Segunda que nunca deve falar.");
        assert!(wait_until(|| q.is_speaking(), Duration::from_secs(2)));
        let t = Instant::now();
        assert!(q.stop(), "havia fala para calar");
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "kill demorou {:?}",
            t.elapsed()
        );
        // Fila não retoma a pendente nem fica "falando".
        assert!(wait_until(|| !q.is_speaking(), Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!q.is_speaking());
        // Depois do stop, falar de novo funciona (generation nova).
        let q2 = q.clone();
        q.speak("De novo.");
        assert!(wait_until(|| q2.is_speaking(), Duration::from_secs(2)));
        assert!(q.stop());
    }

    #[test]
    fn gate_barge_in_para_wake_eco_e_ducking() {
        let q = SpeechQueue::spawn(fake_player("30"));
        let gate = BargeInGate::new(q.clone(), vec!["deskdive".into()]);
        // Fora da fala: fluxo normal.
        assert_eq!(
            gate.on_transcript("abre o navegador", Instant::now()),
            BargeAction::PassThrough
        );

        q.speak("Estou falando uma sentença bem longa para testar o barge in.");
        assert!(wait_until(|| q.is_speaking(), Duration::from_secs(2)));
        let now = Instant::now();
        // Eco do próprio TTS ignorado; fala qualquer em ducking.
        assert_eq!(
            gate.on_transcript("falando uma sentença bem longa", now),
            BargeAction::IgnoreEcho
        );
        assert_eq!(
            gate.on_transcript("abre o navegador", now),
            BargeAction::Ducked
        );
        assert!(q.is_speaking(), "eco/ducking não calam a voz");
        // "para" pt cala de verdade.
        assert_eq!(
            gate.on_transcript("para aí", Instant::now()),
            BargeAction::Stopped(StopCommand::Para)
        );
        assert!(wait_until(|| !q.is_speaking(), Duration::from_secs(2)));

        // Wake durante a fala interrompe e entrega o resto.
        q.speak("Outra sentença longa falando sem parar aqui.");
        assert!(wait_until(|| q.is_speaking(), Duration::from_secs(2)));
        assert_eq!(
            gate.on_transcript("deskdive abre o navegador", Instant::now()),
            BargeAction::InterruptAndListen {
                rest: "abre o navegador".into()
            }
        );
        assert!(wait_until(|| !q.is_speaking(), Duration::from_secs(2)));

        // Cauda anti-eco: gate do mic já soltou (300ms), eco tardio do STT
        // ainda é ignorado; fala real volta ao fluxo normal.
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(
            gate.on_transcript("outra sentença longa falando", Instant::now()),
            BargeAction::IgnoreEcho
        );
        assert_eq!(
            gate.on_transcript("abre o navegador", Instant::now()),
            BargeAction::PassThrough
        );
    }

    /// Pipeline estilo piper|player: matar só o sh deixaria os dois
    /// sleeps órfãos; o stop precisa matar o process group inteiro.
    #[cfg(unix)]
    #[test]
    fn stop_mata_pipeline_inteiro_sem_orfao() {
        let builder: CommandBuilder = Arc::new(|_sentence| {
            let mut c = Command::new("sh");
            c.args(["-c", "exec sleep 41.37 | sleep 42.37"]);
            c
        });
        let q = SpeechQueue::spawn(builder);
        q.speak("Sentença longa do pipeline.");
        assert!(wait_until(|| q.is_speaking(), Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(200));
        let vivos = || {
            Command::new("pgrep")
                .args(["-f", "sleep 4[12].37"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).lines().count())
                .unwrap_or(0)
        };
        assert!(vivos() >= 2, "pipeline não subiu");
        let t = Instant::now();
        assert!(q.stop());
        assert!(
            wait_until(|| vivos() == 0, Duration::from_secs(2)),
            "sobrou órfão do pipeline"
        );
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}
