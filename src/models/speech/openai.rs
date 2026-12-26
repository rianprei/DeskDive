//! Transcriptions take a file, not an unbounded microphone stream. End a WAV
//! on trailing silence or at the segment limit, and flush the final partial WAV.
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::StreamExt;
use uuid::Uuid;

use super::{Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent};
use crate::models::brain::transport::{Events, Transport, invalid_response, output};
use crate::models::exchange::{
    bounded::{BoundedWire, Reports},
    usage::Billing,
};

impl ProfileConfig {
    pub(crate) fn transcription_hint(&self) -> Result<Option<&str>, ModelError> {
        let Some(language) = self.transcription_language.as_deref() else {
            return Ok(None);
        };
        if !matches!(
            self.adapter.as_str(),
            "openai-transcription" | "openai-transcribe" | "openai-stt"
        ) {
            return Err(ModelError::Config(
                "transcription_language requires an OpenAI transcription provider".into(),
            ));
        }
        match language {
            "auto" => Ok(None),
            code if code.len() == 2 && code.bytes().all(|b| b.is_ascii_lowercase()) => {
                Ok(Some(code))
            }
            _ => Err(ModelError::Config(
                "Expected transcription_language = auto or a two-letter lowercase language code"
                    .into(),
            )),
        }
    }
}

const RATE: usize = 16_000;
const BLOCK: usize = RATE / 50;
const PRE_ROLL: usize = 4 * BLOCK; // 80 ms, including the first loud block
const MIN_FLOOR: f32 = 160.0;
const MAX_FLOOR: f32 = 512.0;
const MAX_SAMPLES: usize = RATE * 30;
const SILENCE: usize = RATE * 2 / 5;

fn stream_rejected(message: &str) -> bool {
    let status = message
        .split_once(" (")
        .map_or(message, |(status, _)| status);
    matches!(status, "HTTP 400" | "HTTP 422" | "HTTP 501")
}

#[derive(Clone)]
pub(super) struct Transcriber {
    billing: Billing,
    local: bool,
    transport: Transport,
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    streaming: Arc<AtomicBool>,
}

impl Transcriber {
    pub fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        billing: Billing,
    ) -> Result<Self, ModelError> {
        let endpoint = profile.endpoint_url()?;
        let transport =
            Transport::new(endpoint, key, "authorization")?.with_headers(&profile.headers)?;
        if transport.websocket() {
            return Err(ModelError::Config(
                "Transcription requires an HTTP endpoint".into(),
            ));
        }
        let model = profile
            .model_id()
            .ok_or_else(|| ModelError::Config("Transcription requires a model".into()))?;
        Ok(Self {
            language: profile.transcription_hint()?.map(str::to_owned),
            prompt: profile.transcription_prompt.clone(),
            billing,
            local: url::Url::parse(endpoint)
                .ok()
                .is_some_and(|url| match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain("localhost")) => true,
                    _ => false,
                }),
            transport,
            streaming: Arc::new(AtomicBool::new(model != "whisper-1")),
            model,
        })
    }

    async fn transcribe(
        &self,
        ctx: &Ctx,
        pcm: &[i16],
        events: &Events<SpeechEvent>,
    ) -> Result<(), ModelError> {
        let try_stream = self.streaming.load(Ordering::Relaxed);
        let send = async |stream| {
            let boundary = Uuid::new_v4().simple().to_string();
            let request = self
                .transport
                .post("/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(multipart(
                    &boundary,
                    &self.model,
                    self.language.as_deref(),
                    self.prompt.as_deref(),
                    pcm,
                    stream,
                ));
            BoundedWire::start(ctx, &self.billing, Reports::Cumulative(None), || request)
                .await
                .map_err(|e| e.error)
        };
        let (mut records, retried_without_streaming) = match send(try_stream).await {
            Ok(records) => (records, false),
            Err(ModelError::Transport(ref msg)) if try_stream && stream_rejected(msg) => {
                (send(false).await?, true)
            }
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        while let Some(record) = records.next().await.map_err(|e| e.error)? {
            match record["type"].as_str() {
                Some("transcript.text.delta") => {
                    text.push_str(record["delta"].as_str().ok_or_else(invalid_response)?);
                    events.emit(SpeechEvent::Partial(text.clone())).await?;
                }
                Some("transcript.text.done") | None => {
                    let final_text = record["text"].as_str().ok_or_else(invalid_response)?;
                    if retried_without_streaming {
                        self.streaming.store(false, Ordering::Relaxed);
                    }
                    events.emit(SpeechEvent::Final(final_text.into())).await?;
                    return events.emit(SpeechEvent::SpeechEnded).await;
                }
                _ => {}
            }
        }
        Err(ModelError::Protocol(
            "Transcription ended without final text".into(),
        ))
    }
}

// Zero padding can share a block with a short clip. Keep it in the WAV
// and count the trailing samples toward the pause without diluting the RMS.
fn block_level(block: &[i16]) -> (f32, usize) {
    let Some(last) = block.iter().rposition(|&s| s != 0) else {
        return (0.0, block.len());
    };
    let first = block.iter().take_while(|&&s| s == 0).count();
    let signal = &block[first..=last];
    let energy: u64 = signal
        .iter()
        .map(|&s| {
            let x = i64::from(s);
            (x * x) as u64
        })
        .sum();
    let rms = (energy as f32 / signal.len() as f32).sqrt();
    (rms, block.len() - last - 1)
}

struct VoiceGate {
    floor: f32,
    pre_roll: VecDeque<i16>,
    controlled: bool,
    pending_samples: usize,
    in_speech: bool,
    quiet: usize,
    samples: Vec<i16>,
}

impl VoiceGate {
    fn new() -> Self {
        Self {
            floor: MIN_FLOOR,
            controlled: false,
            pre_roll: VecDeque::with_capacity(PRE_ROLL),
            pending_samples: 0,
            in_speech: false,
            quiet: 0,
            samples: Vec::new(),
        }
    }

    // A clip consisting of just one loud block can also be confirmed by
    // digital silence or EOF. A lone spike amid mic noise doesn't qualify.
    fn isolated_burst(&self) -> bool {
        self.pending_samples != 0 && self.pending_samples == self.pre_roll.len()
    }

    fn starts(&mut self, block: &[i16], level: f32) -> bool {
        let loud = level >= 3.0 * self.floor;
        if (loud && self.pending_samples != 0) || (level == 0.0 && self.isolated_burst()) {
            self.pending_samples = 0;
            return true;
        }

        self.pending_samples = if loud { block.len() } else { 0 };
        // At startup the onset threshold can be below MAX_FLOOR. Let even
        // an unconfirmed peak in the ambient range inform the next block.
        if !loud || level <= MAX_FLOOR {
            // Adapt upward quickly within the ambient cap so a short warm-up noise
            // raises the noise floor before speech starts, while decaying slowly.
            let alpha = if level > self.floor { 0.40 } else { 0.05 };
            self.floor = (self.floor + alpha * (level - self.floor)).clamp(MIN_FLOOR, MAX_FLOOR);
        }
        if level == 0.0 && !self.controlled {
            self.pre_roll.clear();
        } else {
            let excess = (self.pre_roll.len() + block.len()).saturating_sub(if self.controlled {
                RATE / 10 + BLOCK
            } else {
                PRE_ROLL
            });
            self.pre_roll.drain(..excess);
            self.pre_roll.extend(block);
        }
        false
    }
}

enum Segment {
    Start,
    /// Mid-utterance snapshot for wake detection; never commits a command.
    Snapshot(Pcm),
    Early(Pcm),
    Retract,
    Commit(Pcm),
}

/// End-of-speech pause actually required. A clean utterance (voiced at
/// least 400 ms, peak at least 8x the noise floor, trailing quiet back
/// near the floor) may end at `fast`; anything else keeps `silence` so a
/// low-SNR command is not cut at an internal pause. Frente-6 battery
/// (docs/frente6-wake-medicao.md): no utterance split in 50 battery items.
fn silence_needed(
    voiced: usize,
    peak: f32,
    quiet_peak: f32,
    floor: f32,
    silence: usize,
    fast: usize,
) -> usize {
    if voiced >= RATE * 2 / 5 && peak >= 8.0 * floor && quiet_peak <= 1.5 * floor {
        fast.min(silence)
    } else {
        silence
    }
}

fn segments(
    ctx: Ctx,
    mut pcm: Input<Pcm>,
    policy: Option<super::CapturePolicy>,
) -> Output<Segment> {
    output(ctx, move |events| async move {
        let mut gate = VoiceGate::new();
        gate.controlled = policy.is_some();
        let (early, silence, fast_silence, snapshot_voiced, minimum, check) =
            policy.map_or((SILENCE, SILENCE, SILENCE, 0, 0, None), |cfg| {
                (
                    cfg.early,
                    cfg.silence,
                    cfg.fast_silence,
                    cfg.snapshot_voiced,
                    cfg.minimum,
                    cfg.check,
                )
            });
        let mut block = Vec::with_capacity(BLOCK);
        let mut speculative = false;
        let mut overflow = false;
        let mut voiced = 0;
        let mut peak = 0.0f32;
        let mut quiet_peak = 0.0f32;
        let mut snapshot_done = false;
        let mut frame = Vec::new().into_iter();
        loop {
            let mut eof = false;
            while block.len() < BLOCK {
                if let Some(sample) = frame.next() {
                    block.push(sample);
                    if gate.in_speech
                        && [early, silence, fast_silence].contains(&(gate.quiet + block.len()))
                        && block_level(&block).0 < 2.0 * gate.floor
                    {
                        break;
                    }
                } else if let Some(next) = pcm.next().await {
                    tokio::task::consume_budget().await;
                    frame = next.into_iter();
                } else {
                    eof = true;
                    break;
                }
            }
            let (level, padding) = block_level(&block);
            if !gate.in_speech {
                let pending = gate.pending_samples;
                if !gate.starts(&block, level) {
                    gate.quiet = padding;
                    block.clear();
                    if !eof {
                        continue;
                    }
                    if !gate.isolated_burst() || minimum > 0 {
                        break;
                    }
                }
                voiced = pending;
                peak = level;
                quiet_peak = 0.0;
                snapshot_done = false;
                gate.samples.extend(gate.pre_roll.drain(..));
                if voiced >= minimum {
                    events.emit(Segment::Start).await?;
                }
            }
            gate.samples.extend_from_slice(&block);
            if level < 2.0 * gate.floor {
                gate.quiet += block.len();
                quiet_peak = quiet_peak.max(level);
            } else {
                let previous = voiced;
                voiced += block.len() - padding;
                peak = peak.max(level);
                quiet_peak = 0.0;
                if previous < minimum && voiced >= minimum {
                    events.emit(Segment::Start).await?;
                }
                gate.quiet = padding;
                if speculative {
                    events.emit(Segment::Retract).await?;
                    speculative = false;
                }
            }
            block.clear();
            // Wake snapshot: once per utterance, while still speaking, so
            // the wake phrase is transcribed during the command instead of
            // after it. The committed final still comes from Early/Commit.
            if snapshot_voiced > 0
                && !snapshot_done
                && !overflow
                && gate.quiet == 0
                && voiced >= snapshot_voiced
            {
                snapshot_done = true;
                events.emit(Segment::Snapshot(gate.samples.clone())).await?;
            }
            let full = gate.samples.len() >= MAX_SAMPLES;
            let needed =
                silence_needed(voiced, peak, quiet_peak, gate.floor, silence, fast_silence);
            let pause = gate.quiet >= needed && check.is_none_or(|test| test(&gate.samples));
            gate.in_speech = !pause;
            // A file can flush at EOF or roll over at the WAV limit. Neither
            // boundary authorizes a live command. Drop an oversized utterance
            // through its next pause so its tail cannot become a new command.
            if gate.controlled && full && !pause {
                overflow = true;
            }
            if eof || full || pause {
                if gate.controlled && pause {
                    let keep = gate.quiet.min(RATE / 10).min(gate.samples.len());
                    gate.pre_roll
                        .extend(&gate.samples[gate.samples.len() - keep..]);
                }
                if (!gate.controlled || (pause && !overflow))
                    && gate.samples.len() > gate.quiet
                    && voiced >= minimum
                {
                    events
                        .emit(Segment::Commit(std::mem::take(&mut gate.samples)))
                        .await?;
                } else if speculative {
                    events.emit(Segment::Retract).await?;
                }
                gate.samples.clear();
                speculative = false;
                if pause {
                    overflow = false;
                }
            } else if !speculative
                && !overflow
                && gate.quiet >= early
                && voiced >= minimum
                && gate.samples.len() > gate.quiet
            {
                speculative = true;
                events.emit(Segment::Early(gate.samples.clone())).await?;
            }
            if eof {
                break;
            }
        }
        Ok(())
    })
}

// Keep the microphone draining even while a committed upload or a Decider
// is pending. Bound the queue by utterance events, not by tiny PCM packets.
fn continuous(mut segments: Output<Segment>) -> Output<Segment> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                next = segments.next() => {
                    let Some(event) = next else { break };
                    if tx.send(event).await.is_err() { break; }
                }
            }
        }
    });
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed()
}

impl Speech for Transcriber {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let mut policy = super::POLICY.try_with(|slot| slot.take()).ok().flatten();
        let pcm = match policy.as_mut().and_then(|p| p.local_only.take()) {
            Some(local) if self.local => local,
            Some(_) => {
                return futures::stream::once(async {
                    Err(ModelError::Config(
                        "Wake words require local transcription".into(),
                    ))
                })
                .boxed();
            }
            None => pcm,
        };
        let controlled = policy.is_some();
        let chunks = segments(ctx.clone(), pcm, policy);
        let mut chunks = if controlled {
            continuous(chunks)
        } else {
            chunks
        };
        let client = self.clone();
        output(ctx.clone(), move |events| async move {
            let request = |samples: Pcm| {
                let client = client.clone();
                let request_ctx = ctx.clone();
                output(ctx.clone(), move |events| async move {
                    client.transcribe(&request_ctx, &samples, &events).await
                })
            };
            // Each speculative stream owns one revision. Dropping it cancels
            // the HTTP request and discards its buffered deltas together.
            let mut active: Option<Output<SpeechEvent>> = None;
            // Snapshot transcription runs beside the speculative one; its
            // result is only ever a Partial (wake detection), never the
            // committed final, and Commit drops it.
            let mut snapshot: Option<Output<SpeechEvent>> = None;
            let mut text = None;
            loop {
                tokio::select! {
                    biased;
                    chunk = chunks.next() => match chunk.transpose()? {
                        None => return Ok(()),
                        Some(Segment::Start) => events.emit(SpeechEvent::SpeechStarted).await?,
                        Some(Segment::Snapshot(samples)) => snapshot = Some(request(samples)),
                        Some(Segment::Early(samples)) => active = Some(request(samples)),
                        Some(Segment::Retract) => {
                            active = None;
                            text = None;
                            events.emit(SpeechEvent::Partial(String::new())).await?;
                        }
                        Some(Segment::Commit(samples)) => {
                            snapshot = None;
                            if let Some(done) = text.take() {
                                events.emit(SpeechEvent::Final(done)).await?;
                                events.emit(SpeechEvent::SpeechEnded).await?;
                            } else {
                                let mut committed = active.take().unwrap_or_else(|| request(samples));
                                while let Some(event) = committed.next().await {
                                    events.emit(event?).await?;
                                }
                            }
                        }
                    },
                    result = async { active.as_mut().unwrap().next().await }, if active.is_some() => match result {
                        Some(Ok(SpeechEvent::Final(done))) => {
                            active = None;
                            events.emit(SpeechEvent::Partial(done.clone())).await?;
                            text = Some(done);
                        }
                        Some(Ok(partial)) => events.emit(partial).await?,
                        // Retry a failed speculative upload only at commit.
                        Some(Err(_)) | None => active = None,
                    },
                    result = async { snapshot.as_mut().unwrap().next().await }, if snapshot.is_some() => match result {
                        // Wake detection only: a snapshot final is a partial,
                        // and its SpeechEnded must not end the utterance.
                        Some(Ok(SpeechEvent::Final(done))) => {
                            snapshot = None;
                            events.emit(SpeechEvent::Partial(done)).await?;
                        }
                        Some(Ok(SpeechEvent::Partial(partial))) => {
                            events.emit(SpeechEvent::Partial(partial)).await?
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => snapshot = None,
                    }
                }
            }
        })
    }
}

// The frozen reqwest feature set omits multipart. Each upload has a fresh
// boundary, a model field, an optional stream field, and a little-endian PCM WAV.
fn multipart(
    boundary: &str,
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
    pcm: &[i16],
    stream: bool,
) -> Vec<u8> {
    let size = (pcm.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(pcm.len() * 2 + 256 + boundary.len() * 4 + model.len());
    let push_field = |buf: &mut Vec<u8>, name: &str| {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(boundary.as_bytes());
        buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        buf.extend_from_slice(name.as_bytes());
        buf.push(b'"');
    };
    push_field(&mut bytes, "model");
    bytes.extend_from_slice(b"\r\n\r\n");
    bytes.extend_from_slice(model.as_bytes());
    bytes.extend_from_slice(b"\r\n");
    if let Some(code) = language {
        push_field(&mut bytes, "language");
        bytes.extend_from_slice(b"\r\n\r\n");
        bytes.extend_from_slice(code.as_bytes());
        bytes.extend_from_slice(b"\r\n");
    }
    if let Some(prompt) = prompt {
        push_field(&mut bytes, "prompt");
        bytes.extend_from_slice(b"\r\n\r\n");
        bytes.extend_from_slice(prompt.as_bytes());
        bytes.extend_from_slice(b"\r\n");
    }
    if stream {
        push_field(&mut bytes, "stream");
        bytes.extend_from_slice(b"\r\n\r\ntrue\r\n");
    }
    push_field(&mut bytes, "file");
    bytes.extend_from_slice(b"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n");

    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + size).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1_u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&(RATE as u32).to_le_bytes());
    bytes.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&size.to_le_bytes());
    for &sample in pcm {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes.extend_from_slice(b"\r\n--");
    bytes.extend_from_slice(boundary.as_bytes());
    bytes.extend_from_slice(b"--\r\n");
    bytes
}

#[cfg(test)]
mod tests {
    use super::{RATE, silence_needed, stream_rejected};

    #[test]
    fn adaptive_silence_only_shortens_clean_loud_utterances() {
        let (silence, fast) = (RATE * 600 / 1000, RATE * 350 / 1000);
        // Clean loud: 400 ms+ voiced, peak 20x floor, quiet back at floor.
        assert_eq!(
            silence_needed(RATE / 2, 3200.0, 160.0, 160.0, silence, fast),
            fast
        );
        // Short, quiet, or noisy-tail utterances keep the full pause.
        assert_eq!(
            silence_needed(RATE / 4, 3200.0, 0.0, 160.0, silence, fast),
            silence
        );
        assert_eq!(
            silence_needed(RATE / 2, 800.0, 0.0, 160.0, silence, fast),
            silence
        );
        assert_eq!(
            silence_needed(RATE / 2, 3200.0, 400.0, 160.0, silence, fast),
            silence
        );
        // Fast never exceeds the configured silence.
        assert_eq!(
            silence_needed(RATE / 2, 3200.0, 0.0, 160.0, fast, silence),
            fast
        );
    }

    #[test]
    fn retry_only_recognized_http_statuses_with_or_without_details() {
        for status in ["HTTP 400", "HTTP 422", "HTTP 501"] {
            assert!(stream_rejected(status));
            assert!(stream_rejected(&format!("{status} (unsupported stream)")));
        }
        for other in [
            "HTTP 4000",
            "HTTP 401",
            "HTTP 503 (HTTP 422)",
            "HTTP request failed",
        ] {
            assert!(!stream_rejected(other));
        }
    }
}
