//! Standalone diagnostics. Only protocol structure crosses the stderr boundary.
//!
//! Adapted from lymvista/DeskDive d05fa9a (v0.4.2 squash, "run --dev
//! redacted tracing"): prompts, message content, credentials and auth
//! headers are never formatted here, only event kinds, sequence numbers,
//! declared tool field names, byte counts and HTTP status codes.
use std::{
    borrow::Cow,
    fmt,
    hash::{BuildHasher, RandomState},
    io::{self, Write},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

use futures::{StreamExt, TryStreamExt, future::BoxFuture, stream};
use serde_json::Value;

use super::{Brain, BrainEvent, BrainInput, Ctx, Input, Output, Usage, chat::Call, tools};
use crate::control::Update;

/// Opt in only after the CLI has selected a local, human-facing `run --dev`.
pub fn with_standalone_trace(brain: Arc<dyn Brain>) -> Arc<dyn Brain> {
    with_standalone_trace_sink(brain, |line| {
        let _ = writeln!(io::stderr(), "{line}");
    })
}

/// Share the standalone CLI's output queue when speech transcription is active.
pub fn with_standalone_trace_sink(
    brain: Arc<dyn Brain>,
    emit: impl Fn(fmt::Arguments<'_>) + Send + Sync + 'static,
) -> Arc<dyn Brain> {
    Arc::new(TracedBrain(brain, Arc::new(emit)))
}

type Sink = Arc<dyn Fn(fmt::Arguments<'_>) + Send + Sync>;
struct TracedBrain(Arc<dyn Brain>, Sink);

impl Brain for TracedBrain {
    fn retire_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, ()> {
        self.0.retire_session(session_id)
    }
    fn usage(&self) -> Usage {
        self.0.usage()
    }
    fn warm(&self, session_id: &str) {
        self.0.warm(session_id);
    }
    fn close_idle(&self, session_id: &str) {
        self.0.close_idle(session_id);
    }
    fn set_hardware_aec(&self, enabled: bool) {
        self.0.set_hardware_aec(enabled);
    }
    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);
        let trace = Trace {
            stream: NEXT_STREAM.fetch_add(1, Ordering::Relaxed),
            generation: ctx.generation_id,
            emit: self.1.clone(),
        };
        let input_trace = trace.clone();
        let input = input.inspect(move |item| input_trace.input(item));
        let event_trace = trace.clone();
        let mut events = self
            .0
            .open(ctx, input.boxed())
            .inspect_ok(move |event| event_trace.event(event));
        // The stream drives its own producer. Scope each poll so an unrelated
        // stream on the same executor cannot inherit the opt-in.
        stream::poll_fn(move |cx| ACTIVE.sync_scope(trace.clone(), || events.poll_next_unpin(cx)))
            .boxed()
    }
}

#[derive(Clone)]
struct Trace {
    stream: u64,
    generation: u64,
    emit: Sink,
}

tokio::task_local! {
    static ACTIVE: Trace;
}

impl Trace {
    fn input(&self, input: &BrainInput) {
        // Kinds only: prompt text, audio samples, frames and tool-result
        // payloads never cross this boundary.
        match input {
            BrainInput::ToolResult { command_id: id, .. } => {
                self.write(format_args!(
                    "event=tool_result command_id={}",
                    command_id(id)
                ));
            }
            BrainInput::Text(_) => self.write(format_args!("event=input_text")),
            BrainInput::Audio(_) => self.write(format_args!("event=input_audio")),
            BrainInput::Observation { .. } => {
                self.write(format_args!("event=input_observation"));
            }
            BrainInput::FlushEpoch { .. } => self.write(format_args!("event=flush_epoch")),
            BrainInput::RotateEpoch(_) => self.write(format_args!("event=rotate_epoch")),
        }
    }

    fn event(&self, event: &BrainEvent) {
        match event {
            BrainEvent::Update { envelope, update } => {
                // Never buffer or render fragments. Even an unfinished command
                // has a safe identity and sequence at every flush boundary.
                let kind = match update {
                    Update::Begin(_) => "begin",
                    Update::Delta(_) => "delta",
                    Update::Cancelled(_) => "cancelled",
                    Update::Ready(_) => "ready",
                    Update::Block(_) => "block",
                    Update::SceneDelta { .. } => "scene_delta",
                    Update::SemanticAction { .. } => "semantic_action",
                };
                self.write(format_args!(
                    "event={kind} command_id={} seq={}",
                    command_id(&envelope.command_id),
                    envelope.seq
                ));
            }
            BrainEvent::ToolWithdrawn { command_id: id, .. } => {
                self.write(format_args!(
                    "event=withdrawn command_id={}",
                    command_id(id)
                ));
            }
            BrainEvent::TextDelta(_) => self.write(format_args!("event=text_delta")),
            BrainEvent::Audio(samples) => {
                self.write(format_args!("event=audio samples={}", samples.len()));
            }
            BrainEvent::EpochStarted { .. } => self.write(format_args!("event=epoch_started")),
            BrainEvent::BarrierReady(_) => self.write(format_args!("event=barrier_ready")),
            BrainEvent::FrameDelivery { .. } => {
                self.write(format_args!("event=frame_delivery"));
            }
            BrainEvent::Finished => self.write(format_args!("event=finished")),
            BrainEvent::Interrupted => self.write(format_args!("event=interrupted")),
        }
    }

    fn write(&self, fields: fmt::Arguments<'_>) {
        (self.emit)(format_args!(
            "[dev] stream={} generation={} {fields}",
            self.stream, self.generation
        ));
    }
}

// Provider IDs are untrusted too. Keep numbered command labels readable,
// and correlate opaque IDs with a per-process tag without retaining them.
fn command_id(id: &str) -> Cow<'_, str> {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    if let Some((prefix, number)) = id.split_once(['-', '_'])
        && matches!(prefix, "cmd" | "call")
        && (1..=10).contains(&number.len())
        && number.bytes().all(|b| b.is_ascii_digit())
    {
        return Cow::Borrowed(id);
    }
    Cow::Owned(format!("#{:016x}", KEY.hash_one(id)))
}

pub(in crate::models) fn http_request() {
    let _ = ACTIVE.try_with(|trace| trace.write(format_args!("event=http_request")));
}

pub(super) fn http_status(status: u16) {
    let _ =
        ACTIVE.try_with(|trace| trace.write(format_args!("event=http_response status={status}")));
}

fn declared_tool(name: &str) -> Option<Value> {
    tools::declarations(super::MotorMode::Unspecified)
        .into_iter()
        .find(|tool| tool["name"] == name)
}

pub(super) fn tool(name: &str, args: &Value, chat: bool) {
    let _ = ACTIVE.try_with(|trace| {
        // Walk the declaration, never arbitrary keys or values from the model.
        let declaration = declared_tool(name);
        let fields: Vec<_> = declaration
            .as_ref()
            .and_then(|tool| tool["parameters"]["properties"].as_object())
            .into_iter()
            .flat_map(|properties| properties.keys().map(String::as_str))
            .chain(chat.then_some("finish_on_success"))
            .filter(|key| args.get(*key).is_some())
            .collect();
        let count = args.as_object().map_or(0, |object| object.len());
        trace.write(format_args!(
            "event=tool tool={} fields={fields:?} extra_fields={}",
            declaration
                .as_ref()
                .and_then(|tool| tool["name"].as_str())
                .unwrap_or("<unknown>"),
            count - fields.len()
        ));
    });
}

// Record the parser boundary even if no Value can be recovered. Never
// format the input or the error message, both of which can contain secrets.
pub(super) fn json(
    field: &'static str,
    call: Option<&Call>,
    bytes: usize,
    parse: impl FnOnce() -> serde_json::Result<Value>,
) -> serde_json::Result<Value> {
    let Ok(trace) = ACTIVE.try_with(Clone::clone) else {
        return parse();
    };
    let context = call
        .map(|call| {
            let name = declared_tool(&call.name)
                .and_then(|tool| tool["name"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "<unknown>".into());
            format!(" command_id={} tool={name}", command_id(&call.id))
        })
        .unwrap_or_default();
    trace.write(format_args!(
        "event=parse parser=json field={field}{context} bytes={bytes}"
    ));
    parse().inspect_err(|error| {
        trace.write(format_args!(
            "event=malformed_json field={field}{context} category={:?} line={} column={}",
            error.classify(),
            error.line(),
            error.column()
        ));
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{Action, Envelope};
    use std::{sync::Mutex, time::Duration};

    const SECRET: &str = "SECRET_PROMPT_AND_CREDENTIAL";

    fn collector() -> (Sink, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = lines.clone();
        let sink: Sink = Arc::new(move |line: fmt::Arguments<'_>| {
            sink_lines.lock().unwrap().push(line.to_string());
        });
        (sink, lines)
    }

    struct Fake;

    impl Brain for Fake {
        fn open(&self, _ctx: Ctx, _input: Input<BrainInput>) -> Output<BrainEvent> {
            stream::iter([
                Ok(BrainEvent::TextDelta(SECRET.into())),
                Ok(BrainEvent::Update {
                    envelope: Envelope {
                        session_id: SECRET.into(),
                        generation_id: 7,
                        seq: 3,
                        command_id: SECRET.into(),
                        observation_id: None,
                        scene_revision: 0,
                    },
                    update: Update::Ready(Action::Text(SECRET.into())),
                }),
                Ok(BrainEvent::ToolWithdrawn {
                    command_id: SECRET.into(),
                    turn_id: 1,
                }),
                Ok(BrainEvent::Finished),
            ])
            .boxed()
        }
    }

    #[tokio::test]
    async fn trace_emits_only_protocol_structure() {
        let (sink, lines) = collector();
        let brain = with_standalone_trace_sink(Arc::new(Fake), move |line| sink(line));
        let ctx = Ctx {
            budget: None,
            execution_mode: Default::default(),
            command_origin: None,
            memory: Default::default(),
            session_id: SECRET.into(),
            generation_id: 7,
            deadline: tokio::time::Instant::now() + Duration::from_secs(5),
            cancellation_token: Default::default(),
        };
        let mut events = brain.open(ctx, stream::empty().boxed());
        while events.next().await.is_some() {}
        let (input_sink, input_lines) = collector();
        let trace = Trace {
            stream: 1,
            generation: 7,
            emit: input_sink,
        };
        trace.input(&BrainInput::Text(SECRET.into()));
        let all = format!(
            "{}\n{}",
            lines.lock().unwrap().join("\n"),
            input_lines.lock().unwrap().join("\n")
        );
        assert!(!all.contains(SECRET), "{all}");
        assert!(!all.to_ascii_lowercase().contains("authorization"), "{all}");
        assert!(all.contains("event=text_delta"), "{all}");
        assert!(all.contains("event=ready command_id=#"), "{all}");
        assert!(all.contains("seq=3"), "{all}");
        assert!(all.contains("event=withdrawn command_id=#"), "{all}");
        assert!(all.contains("event=finished"), "{all}");
        assert!(all.contains("event=input_text"), "{all}");
        assert_eq!(command_id("cmd-42"), "cmd-42");
        assert!(command_id(SECRET).starts_with('#'));
    }

    #[tokio::test]
    async fn tool_and_json_trace_never_format_values() {
        let (sink, lines) = collector();
        let trace = Trace {
            stream: 2,
            generation: 7,
            emit: sink,
        };
        ACTIVE
            .scope(trace, async {
                tool(
                    "click",
                    &serde_json::json!({
                        "target": {"query": SECRET},
                        "authorization": SECRET,
                        "extra": 1,
                    }),
                    true,
                );
                let call = Call {
                    id: SECRET.into(),
                    name: "click".into(),
                    arguments: SECRET.into(),
                    extra_content: None,
                };
                let malformed = format!("{{\"key\":\"{SECRET}\"");
                let _ = json("arguments", Some(&call), malformed.len(), || {
                    serde_json::from_str::<Value>(&malformed)
                });
                http_status(401);
            })
            .await;
        let all = lines.lock().unwrap().join("\n");
        assert!(!all.contains(SECRET), "{all}");
        assert!(!all.to_ascii_lowercase().contains("authorization"), "{all}");
        assert!(all.contains("event=tool tool=click"), "{all}");
        assert!(all.contains("fields=[\"target\"]"), "{all}");
        assert!(all.contains("extra_fields=2"), "{all}");
        assert!(all.contains("event=malformed_json"), "{all}");
        assert!(all.contains("event=http_response status=401"), "{all}");
    }
}
