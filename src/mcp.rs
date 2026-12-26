//! Line-delimited JSON-RPC. Only the transport writes to stdout.
use std::{collections::VecDeque, sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{DynamicImage, RgbaImage, codecs::jpeg::JpegEncoder, imageops};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::{
    io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::broadcast,
};
use xxhash_rust::xxh3::xxh3_128;

use crate::{
    control::{
        self, Action, ActionBlock, ActionBlockStep, ControlError, ControlHandle, ControlStatus,
        Envelope, SessionEvent, SessionState, Update,
    },
    daemon::{DaemonIpc, GrantOwner},
    desktop::{CaptureRequest, DesktopError, NormRect, Observation, Rect},
    host::{
        Assessment, Host, HostError, HostObservation, IpcHost, LocalHost, Rejection, ReviewId,
        SubmissionOutcome,
    },
    models::{ModelError, brain},
    overlay::OverlayShape,
    ui_copy::ERR_MCP_BLOCKED,
};

#[derive(Debug, Error)]
pub enum McpError {
    #[error("MCP is unavailable")]
    Unavailable,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Host(#[from] HostError),
}

/// All desktop requests go through the owner. Stdout is reserved for JSON-RPC.
pub async fn serve_stdio(host: &LocalHost) -> Result<(), McpError> {
    serve_standalone(host, BufReader::new(io::stdin()), io::stdout()).await
}

pub async fn serve_stdio_over_ipc(host: &IpcHost) -> Result<(), McpError> {
    serve_loop(
        Endpoint { host, local: None },
        BufReader::new(io::stdin()),
        io::stdout(),
        None,
    )
    .await
}

enum Packet {
    Request(Value),
    Response(Value),
}

impl Packet {
    fn calls(&self, tool: &str) -> bool {
        matches!(self, Packet::Request(value)
            if value["method"] == "tools/call" && value["params"]["name"] == tool)
    }
}

/// Run the stdio protocol on any pair of asynchronous streams.
pub async fn serve_rw(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_loop(
        Endpoint::local(&LocalHost::new(control)),
        reader,
        writer,
        None,
    )
    .await
}

/// Run the standalone stdio protocol on any pair of asynchronous streams,
/// flushing pending replies and exiting once the session terminates.
pub async fn serve_rw_standalone(
    control: ControlHandle,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_standalone(&LocalHost::new(control), reader, writer).await
}

pub use serve_rw as serve_rw_attached;

pub async fn serve_rw_over_ipc(
    ipc: Arc<dyn DaemonIpc>,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    serve_loop(
        Endpoint {
            host: &IpcHost::new(ipc),
            local: None,
        },
        reader,
        writer,
        None,
    )
    .await
}

#[derive(Clone, Copy)]
struct Endpoint<'a> {
    host: &'a dyn Host,
    // The IPC representation is JPEG. Local frames can skip JPEG encoding
    // entirely for unchanged views.
    local: Option<&'a LocalHost>,
}

impl<'a> Endpoint<'a> {
    fn local(host: &'a LocalHost) -> Self {
        Self {
            host,
            local: Some(host),
        }
    }
}

struct StopWatcher<'a> {
    control: &'a ControlHandle,
    events: broadcast::Receiver<SessionEvent>,
    terminated: bool,
    check_status: bool,
}

impl<'a> StopWatcher<'a> {
    async fn new(control: &'a ControlHandle) -> Result<Self, McpError> {
        let events = control.events().await?;
        let terminated = control.status().await?.state == SessionState::Terminated;
        Ok(Self {
            control,
            events,
            terminated,
            check_status: false,
        })
    }

    async fn wait(&mut self) {
        if self.terminated {
            return;
        }
        loop {
            if self.check_status {
                match self.control.status().await {
                    Ok(status) if status.state != SessionState::Terminated => {
                        self.check_status = false;
                    }
                    Ok(_) | Err(_) => {
                        self.terminated = true;
                        return;
                    }
                }
            }
            match self.events.recv().await {
                Ok(SessionEvent::State(SessionState::Terminated))
                | Err(broadcast::error::RecvError::Closed) => {
                    self.terminated = true;
                    return;
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.check_status = true;
                }
            }
        }
    }
}

async fn serve_standalone(
    host: &LocalHost,
    reader: impl AsyncBufRead + Unpin,
    writer: impl AsyncWrite + Unpin,
) -> Result<(), McpError> {
    let stop = StopWatcher::new(host.control()).await?;
    serve_loop(Endpoint::local(host), reader, writer, Some(stop)).await
}

async fn serve_loop(
    endpoint: Endpoint<'_>,
    mut reader: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    mut stop: Option<StopWatcher<'_>>,
) -> Result<(), McpError> {
    let mut line = Vec::new();
    let mut last_view = None;
    let mut queued = VecDeque::<Packet>::new();
    let mut eof = false;
    loop {
        let terminated = stop.as_ref().is_some_and(|watch| watch.terminated);
        let packet = match queued.pop_front() {
            Some(packet) => packet,
            None if eof || terminated => break,
            None => {
                tokio::select! {
                    biased;
                    _ = async { stop.as_mut().unwrap().wait().await }, if stop.is_some() => break,
                    read = reader.read_until(b'\n', &mut line) => {
                        if read? == 0 {
                            break;
                        }
                        decode(&mut line)
                    }
                }
            }
        };
        // Keep ordinary requests and responses ordered. A stop must still reach
        // the owner while a slow action or capture is waiting on the same pipe.
        let active = frame(endpoint, packet, &mut last_view);
        tokio::pin!(active);
        let response = loop {
            let watching = stop.as_ref().is_some_and(|watch| !watch.terminated);
            let stopped = stop.as_ref().is_some_and(|watch| watch.terminated);
            tokio::select! {
                biased;
                response = &mut active => break response,
                _ = async { stop.as_mut().unwrap().wait().await }, if watching => {}
                read = reader.read_until(b'\n', &mut line), if !eof && !stopped && queued.len() < 32 => {
                    if read? == 0 { eof = true; continue; }
                    let mut next = decode(&mut line);
                    if next.calls("session_stop") {
                        let status = endpoint.host.status().await?;
                        if !matches!(status.state, SessionState::Paused | SessionState::Terminated | SessionState::Editing) {
                            let Some(reply) = frame(endpoint, next, &mut None).await else { continue; };
                            next = Packet::Response(reply);
                        }
                    }
                    queued.push_back(next);
                }
            }
        };
        if let Some(response) = response {
            let mut encoded = serde_json::to_vec(&response)?;
            encoded.push(b'\n');
            writer.write_all(&encoded).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

fn decode(line: &mut Vec<u8>) -> Packet {
    let request = match serde_json::from_slice(line) {
        Ok(value) => Packet::Request(value),
        Err(_) => {
            Packet::Response(json!({"jsonrpc":"2.0","id":null,"error":error(-32700,"Parse error")}))
        }
    };
    line.clear();
    request
}

fn error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

async fn frame(
    endpoint: Endpoint<'_>,
    packet: Packet,
    last: &mut Option<SentView>,
) -> Option<Value> {
    let request = match packet {
        Packet::Request(request) => request,
        Packet::Response(response) => return Some(response),
    };
    let id = request.get("id");
    let method = request.get("method").and_then(Value::as_str);
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
    {
        return Some(json!({"jsonrpc":"2.0","id":null,"error":error(-32600,"Invalid Request")}));
    }
    // Notifications carry no id. In particular, never run a fire-and-forget mutation.
    let id = id?;
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let response = match dispatch(endpoint, method?, params, last).await {
        Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
        Err(error) => json!({"jsonrpc":"2.0", "id":id, "error":error}),
    };
    Some(response)
}

async fn dispatch(
    endpoint: Endpoint<'_>,
    method: &str,
    params: Value,
    last: &mut Option<SentView>,
) -> Result<Value, Value> {
    if !params.is_object() {
        return Err(error(-32602, "Invalid params"));
    }
    match method {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-11-25");
            Ok(json!({
                "protocolVersion":version,
                "capabilities":{"tools":{"listChanged":false},"experimental":{"workflow_v1":true,"return_observation":true}},
                "serverInfo":{"name":"deskdive","version":env!("CARGO_PKG_VERSION")}
            }))
        }
        "ping" => Ok(json!({})),
        "tools/call" => call(endpoint, params, last).await,
        "tools/list" => Ok(json!({"tools":tools()})),
        _ => Err(error(-32601, "Method not found")),
    }
}

fn tools() -> Value {
    let number = json!({"type":"integer","minimum":0});
    let text = json!({"type":"string"});
    let point = json!({
        "type":"object","required":["x","y"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1}}
    });
    let target = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"point":point,"query":text}});
    let positive = json!({"type":"integer","minimum":1});
    let rect = json!({"type":"object","required":["x","y","width","height"],
        "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":positive,"height":positive}});
    let region = json!({
        "type":"object","additionalProperties":false,
        "description":"Crop as fractions [0,1] from top left (0,0) to bottom right (1,1) of the full selected monitor or virtual desktop, never pixels or nested inside a previous crop. Minor right/bottom overshoot is clamped; pixel-scale extents are rejected.",
        "required":["x","y","width","height"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1},"width":{"type":"number","exclusiveMinimum":0,"maximum":1},"height":{"type":"number","exclusiveMinimum":0,"maximum":1}}
    });
    let envelope = json!({
        "type":"object","required":["session_id","generation_id","seq","command_id","scene_revision"],
        "properties":{"session_id":text,"generation_id":number,"seq":number,"command_id":text,
            "observation_id":{"type":["integer","null"]},"scene_revision":number}
    });
    let circle = json!({"type":"object","required":["center","radius_px"],"properties":{"center":point,"radius_px":{"type":"number","exclusiveMinimum":0}}});
    let box_shape = json!({"type":"object","required":["bounds"],"properties":{"bounds":rect}});
    let arrow =
        json!({"type":"object","required":["from","to"],"properties":{"from":point,"to":point}});
    let label =
        json!({"type":"object","required":["at","text"],"properties":{"at":point,"text":text}});
    let shape = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
        "circle":circle,
        "box":box_shape,
        "arrow":arrow,
        "label":label
    }});
    let action = json!({
        "type":"object",
        "description":"Exactly one action key (for stopping or clearing overlays, use session_stop or overlay_annotate with shapes: []).",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "text":{"type":"string","description":"Type literal text via Unicode injection; this is not a physical key press, so pages may see an empty KeyboardEvent.code. For a real key press (games, shortcut handlers), use key with a single-character chord instead."},
            "key":{"type":"object","description":"Press a real key chord, e.g. {\"chord\":[\"Down\"]} or {\"chord\":[\"s\"]} for a single printable character as a virtual-key press.","required":["chord"],"properties":{"chord":{"type":"array","items":text,"minItems":1}}},
            "hold":{"type":"object","description":"Hold keys and/or mouse buttons down for ms milliseconds, then release. Use for games: {\"chord\":[\"w\"],\"ms\":2000} walks forward 2s; {\"chord\":[\"mouse_left\"],\"ms\":1500} holds left click to mine; combine, e.g. [\"w\",\"ctrl\"] to sprint. Mouse buttons: mouse_left, mouse_right, mouse_middle. Max 30000 ms.","required":["chord","ms"],"properties":{"chord":{"type":"array","items":text,"minItems":1},"ms":{"type":"integer","minimum":1,"maximum":30000}}},
            "look":{"type":"object","description":"Move the pointer by a relative pixel offset (dx right, dy down). Use to turn the camera when a game has captured the cursor.","required":["dx","dy"],"properties":{"dx":{"type":"integer"},"dy":{"type":"integer"}}},
            "click":{"type":"object","required":["target","button","count"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":255}}},
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "drag":{"type":"object","required":["from","to"],"properties":{"from":target,"to":target}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "inspect":{"type":"object","description":"Refresh the full view or locate a target, or provide region as fractions of the full selected monitor or virtual desktop to capture a native-resolution crop. Subsequent point actions use coordinates within that crop until inspect with no region resets the full view.","properties":{"target":target,"region":region}},
            "wait":{"type":"object","required":["secs","nanos"],"properties":{"secs":number,"nanos":number}},
            "circle":circle,
            "box":box_shape,
            "arrow":arrow,
            "label":label
        }
    });
    let update = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"ready":action,"semantic_action":{"type":"object","required":["intent","target","expected_effect"],
            "properties":{"intent":{"type":"string","description":"Use open_url, launch_app, open_folder (Downloads, Documents, Pictures, Desktop, Music, Videos or File Explorer), search_web, search_youtube, search_spotify (target is the search text), close_tab, close_window (target is the window, or empty for the active one), focus_window or clipboard_paste for native operations."},"target":text,"expected_effect":text}}}});
    let empty = json!({"type":"object","properties":{},"additionalProperties":false});
    let observe = json!({
        "description":"true, or capture options. The reply then carries the frame taken after the action.",
        "type":["boolean","object"],
        "additionalProperties":false,
        "properties":{
            "monitor_id":{"type":"string","minLength":1},
            "max_size":{"type":"array","items":{"type":"integer","minimum":1},"minItems":2,"maxItems":2},
            "after_ms":{"type":"integer","minimum":0,"maximum":MAX_SETTLE_MS,
                "description":"How long to let the screen settle before the capture. Default 400."}
        }
    });
    let workflow_step = json!({
        "type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "click":{"type":"object","required":["target"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":3}}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer","minimum":-20,"maximum":20}}},
            "type_text":{"type":"object","required":["text"],"properties":{"text":text}},
            "press_key":{"type":"object","required":["chord"],"properties":{"chord":{"type":"array","items":text,"minItems":1,"maxItems":8}}},
            "wait":{"type":"object","required":["ms"],"properties":{"ms":{"type":"integer","minimum":0,"maximum":1000}}}
        }
    });
    let workflow = json!({
        "type":"object","additionalProperties":false,"required":["steps"],
        "description":"workflow_v1: 1 to 12 steps in one call (move, click, scroll, type_text, press_key, wait), at least one effect, text totals at most 256 characters, waits at most 1000 ms each and 2000 ms total, 12 s deadline. Steps run in order under the envelope pin; the first error, review or deadline discards the remaining steps. checkpoints lists up to 3 strictly increasing 1-based step numbers before the final step; each returns a JPEG after that step and re-pins later steps to that frame.",
        "properties":{
            "steps":{"type":"array","items":workflow_step,"minItems":1,"maxItems":12},
            "checkpoints":{"type":"array","items":{"type":"integer","minimum":1},"maxItems":3}
        }
    });
    json!([
        {"name":"desktop_observe","description":"Capture a HUD-free JPEG. Optional roi crops pixels after capture and keeps full source bounds, so desktop_act points remain normalized to the full observation. Optional region crops the capture itself; the returned observation bounds become the crop and desktop_act points are normalized within that cropped frame.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "monitor_id":{"type":"string","minLength":1},
                "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
                "roi":rect,
                "region":region,
                "since_observation_id":{"type":"integer","minimum":0,"description":"Pass the latest observation ID from this connection to omit unchanged images."}
            }}},
        {"name":"desktop_act","description":"Submit one action, update or workflow with the observed envelope. Guide blocks desktop input. DryRun returns a plan. StepConfirm and destructive actions require local confirmation. Set return_observation (or its legacy alias observe) to get the screen after the action or workflow in the same reply, which saves a desktop_observe call. A workflow batches 1 to 12 steps into this one call instead of one call per step.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"action":action,"update":update,"workflow":workflow,"observe":observe,"return_observation":observe},"additionalProperties":false}},
        {"name":"overlay_annotate","description":"Append shapes on the captured desktop, including in Guide. An empty list clears the canvas. Unavailable during review.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"base_revision":number,"shapes":{"type":"array","items":shape}},"required":["shapes"],"additionalProperties":false}},
        {"name":"session_status","description":"Read the current session state and revision counters.","inputSchema":empty},
        {"name":"session_take_command","description":"Return and clear the command typed in the DeskDive bar. The client reads this. Do not call it.","inputSchema":empty},
        {"name":"session_finish","description":"Report the end of your turn. The session returns to ready so the user's next key press is not a takeover. Call it once per turn, after the last action.","inputSchema":empty},
        {"name":"session_resume","description":"Check whether local control has resumed. This read-only check cannot clear a pause, stop, edit or pending review.","inputSchema":empty},
        {"name":"session_stop","description":"Stop automation, release held input and flush audio.","inputSchema":empty}
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    envelope: Option<Envelope>,
    action: Option<Action>,
    update: Option<Update>,
    workflow: Option<WorkflowArgs>,
    observe: Option<Value>,
    return_observation: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkflowArgs {
    steps: Vec<ActionBlockStep>,
    #[serde(default)]
    checkpoints: Vec<usize>,
}

/// Upstream caps the canonical workflow request at 16 KiB.
const WORKFLOW_MAX_REQUEST_BYTES: usize = 16_384;
const WORKFLOW_MAX_CHECKPOINTS: usize = 3;

fn validated_workflow(args: &WorkflowArgs) -> Result<(), Value> {
    if serde_json::to_vec(&args.steps)
        .map_or(true, |bytes| bytes.len() > WORKFLOW_MAX_REQUEST_BYTES)
    {
        return Err(error(-32602, "workflow request exceeds 16384 bytes"));
    }
    ActionBlock::workflow(args.steps.clone()).map_err(|err| error(-32602, err.to_string()))?;
    let valid_checkpoints = args.checkpoints.len() <= WORKFLOW_MAX_CHECKPOINTS
        && args
            .checkpoints
            .iter()
            .all(|step| (1..args.steps.len()).contains(step))
        && args.checkpoints.windows(2).all(|pair| pair[0] < pair[1]);
    if !valid_checkpoints {
        return Err(error(
            -32602,
            "checkpoints must be up to 3 strictly increasing step numbers before the final step",
        ));
    }
    Ok(())
}

const DEFAULT_SETTLE_MS: u64 = 400;
const MAX_SETTLE_MS: u64 = 5_000;

/// The capture to take after an action, and how long to let the screen settle first.
fn follow_up(observe: Option<Value>) -> Result<Option<(Observe, Duration)>, Value> {
    let mut options = match observe {
        None | Some(Value::Null | Value::Bool(false)) => return Ok(None),
        Some(Value::Bool(true)) => json!({}),
        Some(options @ Value::Object(_)) => options,
        Some(_) => return Err(error(-32602, "observe is true or a capture options object")),
    };
    let settle = match options
        .as_object_mut()
        .and_then(|fields| fields.remove("after_ms"))
    {
        None => DEFAULT_SETTLE_MS,
        Some(value) => value
            .as_u64()
            .filter(|ms| *ms <= MAX_SETTLE_MS)
            .ok_or_else(|| error(-32602, "after_ms is 0 to 5000"))?,
    };
    Ok(Some((
        capture_params(options)?,
        Duration::from_millis(settle),
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotate {
    envelope: Option<Envelope>,
    base_revision: Option<u64>,
    shapes: Vec<OverlayShape>,
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|err| error(-32602, err.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observe {
    monitor_id: Option<String>,
    max_size: Option<(u32, u32)>,
    roi: Option<Rect>,
    region: Option<NormRect>,
    since_observation_id: Option<u64>,
}

fn capture_params(args: Value) -> Result<Observe, Value> {
    // An explicit null selector must never silently widen a capture.
    if args
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(error(
            -32602,
            "Omit unused capture options instead of passing null",
        ));
    }
    let mut request: Observe = params(args)?;
    if request
        .monitor_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
        || matches!(request.max_size, Some((0, _) | (_, 0)))
        || request
            .roi
            .is_some_and(|roi| roi.width == 0 || roi.height == 0)
        || (request.roi.is_some() && request.region.is_some())
    {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    if let Some(region) = request.region {
        request.region = Some(
            region
                .normalized()
                .map_err(|_| error(-32602, "Invalid capture region or size"))?,
        );
    }
    Ok(request)
}

fn blocked(state: SessionState) -> Value {
    let state = json!(state);
    let message = ERR_MCP_BLOCKED.replacen("{}", state.as_str().unwrap(), 1);
    json!({"code":-32001,"message":message,"data":{"state":state}})
}

fn host_error(err: HostError) -> Value {
    match err {
        HostError::Busy(owner) => control_error(ControlError::Busy(owner)),
        HostError::Blocked(state) => blocked(state),
        HostError::Invalid(message) => error(-32602, message),
        HostError::Control(err) => control_error(err),
        _ => error(-32000, err.to_string()),
    }
}

fn control_error(err: ControlError) -> Value {
    match err {
        ControlError::Busy(owner) => json!({
            "code": -32002,
            "message": "Desktop busy. Retry after the active controller finishes.",
            "data": {"state": "busy", "owner": owner}
        }),
        ControlError::Blocked(state) => blocked(state),
        ControlError::InvalidRoi {
            ref monitor_id,
            bounds,
        } => json!({
            "code": -32602, "message": err.to_string(),
            "data": {"monitor_id":monitor_id, "bounds":bounds}
        }),
        ControlError::InvalidRequest(reason)
        | ControlError::Desktop(DesktopError::InvalidInput(reason)) => error(-32602, reason),
        _ => error(-32000, err.to_string()),
    }
}

/// Structural request failures stay JSON-RPC errors; execution failures are
/// ordinary tool outcomes reported with `isError` per the MCP spec. Reporting
/// execution failures as JSON-RPC errors makes strict clients drop and reopen
/// the stdio connection, which discards the session and invalidates every
/// envelope the caller still holds.
fn failure(err: ControlError) -> Result<Value, Value> {
    match &err {
        ControlError::Busy(_)
        | ControlError::Blocked(_)
        | ControlError::Unavailable
        | ControlError::InvalidRoi { .. }
        | ControlError::InvalidRequest(_)
        | ControlError::Desktop(DesktopError::InvalidInput(_)) => Err(control_error(err)),
        _ => Ok(failed(err)),
    }
}

fn failure_host(err: HostError) -> Result<Value, Value> {
    match err {
        HostError::Control(err) => failure(err),
        err => Err(host_error(err)),
    }
}

fn failed(reason: impl std::fmt::Display) -> Value {
    tool_result(json!({"status":"failed","reason":reason.to_string()}), true)
}

fn tool_result(data: Value, failed: bool) -> Value {
    json!({
        "content":[{"type":"text","text":data.to_string()}],
        "structuredContent":data,
        "isError":failed,
    })
}

fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("mcp-{}", status.next_seq),
        seq: status.next_seq,
        observation_id: status.observation_id,
    }
}

async fn call(
    endpoint: Endpoint<'_>,
    request: Value,
    last: &mut Option<SentView>,
) -> Result<Value, Value> {
    let name = request["name"]
        .as_str()
        .ok_or_else(|| error(-32602, "Expected a tool name"))?;
    let args = request
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(error(-32602, "Expected an arguments object"));
    }
    match name {
        "session_status"
        | "session_stop"
        | "session_resume"
        | "session_take_command"
        | "session_finish" => {
            if args != json!({}) {
                return Err(error(-32602, "This tool takes no arguments"));
            }
            if name == "session_stop"
                && let Err(err) = endpoint.host.stop().await
            {
                return failure_host(err);
            }
            if name == "session_finish" {
                return match endpoint.host.finish().await {
                    Ok(()) => Ok(tool_result(json!({}), false)),
                    Err(err) => failure_host(err),
                };
            }
            if name == "session_take_command" {
                let command = match endpoint.host.take_command().await {
                    Ok(command) => command,
                    Err(err) => return failure_host(err),
                };
                return Ok(tool_result(json!({"command": command}), false));
            }
            let status = match endpoint.host.status().await {
                Ok(status) => status,
                Err(err) => return failure_host(err),
            };
            // Never send a local Resume command. A physical stop can arrive
            // even between reading the state and queuing such a command.
            if name == "session_resume" && control::blocked(status.state) {
                return Err(blocked(status.state));
            }
            return Ok(tool_result(json!(status), false));
        }
        "desktop_observe" | "desktop_act" | "overlay_annotate" => {}
        _ => return Err(error(-32602, "Unknown tool")),
    }

    let status = match endpoint.host.status().await {
        Ok(status) => status,
        Err(err) => return failure_host(err),
    };
    if control::blocked(status.state) {
        return Err(blocked(status.state));
    }
    let mut after = None;
    let implicit = || {
        let mut header = envelope(&status);
        if let Some(view) = last.as_ref() {
            header.observation_id = Some(view.id);
        }
        header
    };
    let (header, update) = match name {
        "desktop_observe" => {
            let mut request = capture_params(args)?;
            if let Some(host) = endpoint.local
                && request.monitor_id.is_none()
            {
                request.monitor_id.clone_from(&host.monitor_id);
            }
            let capture = CaptureRequest {
                monitor_id: request.monitor_id.clone(),
                max_size: if request.roi.is_some() {
                    None
                } else {
                    request.max_size
                },
                region: request.region,
            };
            if let Some(local) = endpoint.local {
                let observation = match local.capture(capture, request.roi).await {
                    Ok(observation) => observation,
                    Err(err) => return failure_host(err),
                };
                return screenshot(envelope(&status), observation, request, last).await;
            }
            let obs = match endpoint.host.observe(capture, request.roi).await {
                Ok(obs) => obs,
                Err(err) => return failure_host(err),
            };
            return screenshot_encoded(envelope(&status), obs, request, last, None).await;
        }
        "desktop_act" => {
            let act: Act = params(args)?;
            if act.observe.is_some() && act.return_observation.is_some() {
                return Err(error(
                    -32602,
                    "Provide return_observation or its observe alias, not both",
                ));
            }
            let follow = act.return_observation.or(act.observe);
            if let Some(workflow) = act.workflow {
                if act.action.is_some() || act.update.is_some() {
                    return Err(error(-32602, "Provide one action, update or workflow"));
                }
                validated_workflow(&workflow)?;
                let after = follow_up(follow)?;
                let header = act.envelope.unwrap_or_else(implicit);
                return run_workflow(endpoint, header, workflow, after, last).await;
            }
            let update = match (act.action, act.update) {
                (Some(action), None) => Update::Ready(action),
                (
                    None,
                    Some(
                        update @ (Update::Ready(_)
                        | Update::SemanticAction { .. }
                        | Update::Block(_)),
                    ),
                ) => update,
                _ => return Err(error(-32602, "Provide one action, update or workflow")),
            };
            after = follow_up(follow)?;
            (act.envelope.unwrap_or_else(implicit), update)
        }
        _ => {
            let annotation: Annotate = params(args)?;
            let header = annotation.envelope.unwrap_or_else(implicit);
            let base_revision = annotation.base_revision.unwrap_or(header.scene_revision);
            (
                header,
                Update::SceneDelta {
                    base_revision,
                    changes: annotation.shapes,
                },
            )
        }
    };
    // Apply the limits a model tool call gets (scroll ticks, click count,
    // normalized points, overlay sizes) before anything reaches the owner.
    let update = brain::validated(update).map_err(|err| match err {
        ModelError::Protocol(reason) => error(-32602, reason),
        other => error(-32602, other.to_string()),
    })?;
    let outcome = match endpoint
        .host
        .submit(Some(GrantOwner::Mcp), header, update)
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => return failure_host(err),
    };
    let data = submission_result(outcome)?;
    let Some((capture, settle)) = after else {
        return Ok(data);
    };
    let action = data["structuredContent"].clone();
    // The action is done. A capture that cannot be taken now (the user took
    // control, or the display went away) must not turn it into a failure.
    tokio::time::sleep(settle).await;
    let status = match endpoint.host.status().await {
        Ok(status) => status,
        Err(err) => return Ok(with_note(data, host_error(err))),
    };
    if control::blocked(status.state) {
        return Ok(with_note(data, blocked(status.state)));
    }
    let request = CaptureRequest {
        monitor_id: capture.monitor_id.clone(),
        max_size: capture.max_size,
        region: None,
    };
    match endpoint.host.observe(request, capture.roi).await {
        Ok(observation) => {
            let mut header = envelope(&status);
            header.observation_id = Some(observation.observation_id);
            frame_encoded(header, observation, capture, last, Some(action)).await
        }
        Err(err) => Ok(with_note(data, host_error(err))),
    }
}

/// Run one workflow_v1 batch in a single MCP call. Checkpoints split the
/// batch into owner segments: each segment keeps the envelope pin, a
/// checkpoint capture re-pins the remaining steps to the fresh frame, and
/// the first error, review, plan or deadline discards the tail. Images
/// are discarded when a review or a dry-run plan stops the batch.
async fn run_workflow(
    endpoint: Endpoint<'_>,
    mut header: Envelope,
    workflow: WorkflowArgs,
    after: Option<(Observe, Duration)>,
    last: &mut Option<SentView>,
) -> Result<Value, Value> {
    let total = workflow.steps.len();
    let mut boundaries = workflow.checkpoints.clone();
    boundaries.push(total);
    let deadline = tokio::time::Instant::now() + ActionBlock::WORKFLOW_DEADLINE;
    let mut start = 0usize;
    let mut completed = 0usize;
    let mut segments = Vec::new();
    let mut checkpoint_meta = Vec::new();
    let mut checkpoint_images = Vec::new();
    let mut checkpoint_error: Option<Value> = None;
    let mut stop: Option<(&'static str, bool)> = None;
    let mut discard_images = false;
    for boundary in boundaries {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            segments.push(json!({"status":"failed","reason":"Workflow deadline exceeded; remaining steps discarded"}));
            stop = Some(("workflow_aborted", true));
            break;
        }
        let block =
            ActionBlock::workflow_segment(workflow.steps[start..boundary].to_vec(), remaining)
                .map_err(|err| error(-32602, err.to_string()))?;
        let update = brain::validated(Update::Block(block)).map_err(|err| match err {
            ModelError::Protocol(reason) => error(-32602, reason),
            other => error(-32602, other.to_string()),
        })?;
        let outcome = match endpoint
            .host
            .submit(Some(GrantOwner::Mcp), header.clone(), update)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) if segments.is_empty() => return failure_host(err),
            Err(err) => {
                segments.push(json!({"status":"failed","reason":err.to_string()}));
                stop = Some(("workflow_aborted", true));
                break;
            }
        };
        let data = submission_result(outcome)?;
        let structured = data["structuredContent"].clone();
        segments.push(structured.clone());
        match structured["status"].as_str() {
            Some("block") => match structured["outcome"]["status"].as_str() {
                Some("completed") => completed = boundary,
                Some("planned") => {
                    stop = Some(("planned", false));
                    discard_images = true;
                }
                _ => {
                    completed += structured["outcome"]["completed_steps"]
                        .as_u64()
                        .unwrap_or(0) as usize;
                    let reviewing = structured["outcome"]["state"].as_str() == Some("reviewing");
                    discard_images = reviewing;
                    stop = Some(("workflow_aborted", true));
                }
            },
            Some("reviewing") => {
                stop = Some(("reviewing", false));
                discard_images = true;
            }
            Some("planned") => {
                stop = Some(("planned", false));
                discard_images = true;
            }
            _ => stop = Some(("workflow_aborted", true)),
        }
        if stop.is_some() {
            break;
        }
        start = boundary;
        if boundary == total {
            break;
        }
        // Checkpoint: capture, then re-pin the tail to the fresh frame.
        if let Some((_, settle)) = &after {
            tokio::time::sleep(*settle).await;
        }
        let status = match endpoint.host.status().await {
            Ok(status) if !control::blocked(status.state) => status,
            Ok(status) => {
                checkpoint_error = Some(blocked(status.state));
                stop = Some(("workflow_aborted", true));
                break;
            }
            Err(err) => {
                checkpoint_error = Some(host_error(err));
                stop = Some(("workflow_aborted", true));
                break;
            }
        };
        let request = CaptureRequest {
            monitor_id: after
                .as_ref()
                .and_then(|(capture, _)| capture.monitor_id.clone()),
            max_size: after.as_ref().and_then(|(capture, _)| capture.max_size),
            region: None,
        };
        let roi = after.as_ref().and_then(|(capture, _)| capture.roi);
        match endpoint.host.observe(request, roi).await {
            Ok(observation) => {
                checkpoint_meta.push(json!({
                    "step": boundary,
                    "observation_id": observation.observation_id,
                    "bounds": observation.bounds,
                }));
                checkpoint_images.push(json!({
                    "type":"image","mimeType":"image/jpeg",
                    "data": STANDARD.encode(&observation.image),
                }));
                header = envelope(&status);
                header.observation_id = Some(observation.observation_id);
            }
            Err(err) => {
                // The tail stays pinned to the previous frame.
                checkpoint_error = Some(host_error(err));
            }
        }
    }
    let (status, is_error) = stop.unwrap_or(("workflow_completed", false));
    if discard_images {
        checkpoint_images.clear();
        checkpoint_meta.clear();
    }
    let mut data = json!({
        "status": status,
        "workflow": true,
        "completed_steps": completed,
        "planned_steps": total,
        "segments": segments,
        "checkpoints": checkpoint_meta,
    });
    if let Some(reason) = checkpoint_error {
        data["checkpoint_error"] = if reason["message"].is_null() {
            reason
        } else {
            reason["message"].clone()
        };
    }
    let Some((capture, settle)) = after.filter(|_| !discard_images) else {
        if checkpoint_images.is_empty() {
            return Ok(tool_result(data, is_error));
        }
        let mut content = vec![json!({"type":"text","text":data.to_string()})];
        content.extend(checkpoint_images);
        return Ok(json!({"content":content,"isError":is_error}));
    };
    tokio::time::sleep(settle).await;
    let status = match endpoint.host.status().await {
        Ok(status) if !control::blocked(status.state) => status,
        Ok(status) => {
            return Ok(with_images(
                with_note(tool_result(data, is_error), blocked(status.state)),
                checkpoint_images,
            ));
        }
        Err(err) => {
            return Ok(with_images(
                with_note(tool_result(data, is_error), host_error(err)),
                checkpoint_images,
            ));
        }
    };
    let request = CaptureRequest {
        monitor_id: capture.monitor_id.clone(),
        max_size: capture.max_size,
        region: None,
    };
    match endpoint.host.observe(request, capture.roi).await {
        Ok(observation) => {
            let mut header = envelope(&status);
            header.observation_id = Some(observation.observation_id);
            let reply = frame_encoded(header, observation, capture, last, Some(data)).await?;
            Ok(with_images(reply, checkpoint_images))
        }
        Err(err) => Ok(with_images(
            with_note(tool_result(data, is_error), host_error(err)),
            checkpoint_images,
        )),
    }
}

/// Checkpoint JPEGs ride between the text meta and the final frame.
fn with_images(mut response: Value, images: Vec<Value>) -> Value {
    if images.is_empty() {
        return response;
    }
    if let Some(content) = response["content"].as_array_mut() {
        for (offset, image) in images.into_iter().enumerate() {
            content.insert(1 + offset, image);
        }
    }
    response
}

/// Attach the reason the follow-up frame is missing to the action's own result.
fn with_note(mut response: Value, reason: Value) -> Value {
    let message = reason["message"].clone();
    let mut data = response["structuredContent"].take();
    data["observe_error"] = if message.is_null() { reason } else { message };
    let text = data.to_string();
    response["structuredContent"] = data;
    response["content"] = json!([{"type": "text", "text": text}]);
    response
}

fn submission_result(outcome: SubmissionOutcome) -> Result<Value, Value> {
    let data = match outcome {
        SubmissionOutcome::Applied {
            receipt,
            verification,
        } => {
            let mut data = match verification {
                Assessment::NotRequested => json!({"status":"executed"}),
                Assessment::Evidence(verdict) => {
                    json!({"status":"verified", "verdict":verdict, "elapsed_ms":receipt.execution_ms})
                }
                Assessment::Unavailable(reason) => {
                    json!({"status":"applied_unverified","reason":reason,"retryable":false})
                }
            };
            data["observation_id"] = json!(receipt.observation_id);
            data["timings"] = json!({
                "queued_ms":receipt.queued_ms,
                "grounding_ms":receipt.grounding_ms,
                "execution_ms":receipt.execution_ms
            });
            data
        }
        SubmissionOutcome::Planned(plan) => {
            let mut data = json!(plan);
            data["status"] = json!("planned");
            data["executed"] = json!(false);
            data
        }
        SubmissionOutcome::Block(outcome) => {
            let mut data = json!({"status":"block", "outcome":outcome});
            if matches!(outcome, control::BlockOutcome::Planned { .. }) {
                data["executed"] = json!(false);
            }
            return Ok(tool_result(
                data,
                matches!(outcome, control::BlockOutcome::Aborted { .. }),
            ));
        }
        SubmissionOutcome::Reviewing(ReviewId(id)) => json!({
            "status":"reviewing","review_id":id,"reason":"Awaiting confirmation on the desktop"
        }),
        SubmissionOutcome::Rejected(rejection) => {
            return match rejection {
                Rejection::Busy(owner) => Err(host_error(HostError::Busy(owner))),
                Rejection::Blocked(state) => Err(blocked(state)),
                Rejection::Nack {
                    reason,
                    current_generation,
                    current_revision,
                } => Ok(tool_result(
                    json!({"status":"nack","reason":reason,"current_generation":current_generation,"current_revision":current_revision}),
                    true,
                )),
                Rejection::Failed(reason) => Ok(tool_result(
                    json!({"status":"failed","reason":reason}),
                    true,
                )),
                Rejection::Invalid(message) => Err(error(-32602, message)),
            };
        }
    };
    Ok(tool_result(data, false))
}

// One successfully returned viewport per transport. Never retain a screenshot
// or borrow the model's or a confirmation prompt's observation history.
struct SentView {
    id: u64,
    geometry: Value,
    digest: u128,
}

// Source bounds are virtual pixels. Some capture backends return a smaller
// raster, so project the two edges separately and include partial pixels.
fn crop(frame: &RgbaImage, bounds: Rect, roi: Rect, max_size: Option<(u32, u32)>) -> RgbaImage {
    let axis = |offset: u32, extent: u32, source: u32, pixels: u32| {
        let scale = |n| u64::from(n) * u64::from(pixels);
        let start = scale(offset) / u64::from(source);
        let end = scale(offset + extent).div_ceil(u64::from(source));
        (start as u32, (end - start) as u32)
    };
    let (x, width) = axis(
        roi.x.abs_diff(bounds.x),
        roi.width,
        bounds.width,
        frame.width(),
    );
    let (y, height) = axis(
        roi.y.abs_diff(bounds.y),
        roi.height,
        bounds.height,
        frame.height(),
    );
    let cropped = imageops::crop_imm(frame, x, y, width, height).to_image();
    if let Some((w, h)) = max_size
        && (width > w || height > h)
    {
        return DynamicImage::ImageRgba8(cropped)
            .resize(w, h, imageops::FilterType::Triangle)
            .into_rgba8();
    }
    cropped
}

async fn screenshot(
    header: Envelope,
    observation: Observation,
    request: Observe,
    last: &mut Option<SentView>,
) -> Result<Value, Value> {
    frame_result(header, observation, request, last, None).await
}

async fn frame_result(
    mut header: Envelope,
    observation: Observation,
    request: Observe,
    last: &mut Option<SentView>,
    action: Option<Value>,
) -> Result<Value, Value> {
    let bounds = observation.bounds;
    let frame = observation.frame;
    let (width, height) = frame.dimensions();
    let geometry = json!({
        "monitor_id": request.monitor_id,
        "max_size": request.max_size,
        "roi":request.roi,
        "region":request.region,
        "bounds": observation.bounds,
        "monitors": observation.monitors,
        "active_window": observation.active_window,
        "pointer": observation.pointer,
        "width": width,
        "height": height,
    });
    let previous = last
        .as_ref()
        .filter(|view| {
            request.since_observation_id == Some(view.id)
                && header.observation_id == Some(view.id)
                && view.geometry == geometry
        })
        .map(|view| view.digest);
    let encoded = tokio::task::spawn_blocking(move || {
        let cropped = request
            .roi
            .map(|roi| crop(&frame, bounds, roi, request.max_size));
        let frame = cropped.as_ref().unwrap_or(&frame);
        let digest = xxh3_128(frame.as_raw());
        if previous == Some(digest) {
            return Ok((digest, None));
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg).encode_image(frame)?;
        Ok::<_, image::ImageError>((digest, Some((frame.dimensions(), STANDARD.encode(jpeg)))))
    })
    .await;
    let (digest, data) = match encoded {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Ok(failed(format!("Image encode failed: {err}"))),
        Err(_) => return Ok(failed("Image encoder unavailable")),
    };
    let id = observation.observation_id;
    header.observation_id = Some(id);
    *last = Some(SentView {
        id,
        geometry: geometry.clone(),
        digest,
    });
    let Some(((width, height), data)) = data else {
        return Ok(tool_result(
            json!({"status":"unchanged","observation_id":id,"envelope":header}),
            false,
        ));
    };
    // Omit structuredContent on image-bearing responses: clients such as Codex
    // CLI serialize structuredContent alone and drop the sibling image block.
    let mut meta = geometry;
    meta["width"] = json!(width);
    meta["height"] = json!(height);
    meta["observation_id"] = json!(id);
    meta["envelope"] = json!(header);
    if let Some(action) = action {
        meta["action"] = action;
    }
    Ok(json!({
        "content": [
            {"type": "text", "text": meta.to_string()},
            {"type": "image", "mimeType": "image/jpeg", "data": data},
        ],
        "isError": false,
    }))
}

async fn screenshot_encoded(
    header: Envelope,
    observation: HostObservation,
    request: Observe,
    last: &mut Option<SentView>,
    action: Option<Value>,
) -> Result<Value, Value> {
    frame_encoded(header, observation, request, last, action).await
}

async fn frame_encoded(
    mut header: Envelope,
    observation: HostObservation,
    request: Observe,
    last: &mut Option<SentView>,
    action: Option<Value>,
) -> Result<Value, Value> {
    let id = observation.observation_id;
    let bounds = observation.bounds;
    let image = observation.image;
    if let Some(roi) = request.roi
        && (roi.width == 0
            || roi.height == 0
            || !bounds.contains(roi.x, roi.y)
            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
            || roi.height > bounds.height - roi.y.abs_diff(bounds.y))
    {
        return Err(json!({
            "code": -32602,
            "message": "roi must fit inside the display bounds in virtual desktop pixels",
            "data": {"monitor_id": request.monitor_id, "bounds": bounds}
        }));
    }
    let previous = last
        .as_ref()
        .filter(|view| {
            request.since_observation_id == Some(view.id) && header.observation_id == Some(view.id)
        })
        .map(|view| (view.digest, view.geometry.clone()));
    let encoded = tokio::task::spawn_blocking(move || {
        let frame = image::load_from_memory(&image)?.into_rgba8();
        let (full_w, full_h) = frame.dimensions();
        let geometry = json!({
            "monitor_id": request.monitor_id,
            "max_size": request.max_size,
            "roi": request.roi,
            "region": request.region,
            "bounds": bounds,
            "monitors": observation.monitors,
            "active_window": observation.active_window,
            "pointer": observation.pointer,
            "width": full_w,
            "height": full_h,
        });
        let cropped = request
            .roi
            .map(|roi| crop(&frame, bounds, roi, request.max_size));
        let target = cropped.as_ref().unwrap_or(&frame);
        let digest = xxh3_128(target.as_raw());
        let (w, h) = target.dimensions();
        if previous.as_ref().is_some_and(|(prev_digest, prev_geom)| {
            *prev_digest == digest && *prev_geom == geometry
        }) {
            return Ok::<_, image::ImageError>((geometry, w, h, digest, None));
        }
        let encoded = if cropped.is_some() {
            let mut jpeg = Vec::new();
            JpegEncoder::new(&mut jpeg).encode_image(target)?;
            STANDARD.encode(jpeg)
        } else {
            STANDARD.encode(&image)
        };
        Ok((geometry, w, h, digest, Some(encoded)))
    })
    .await;
    let (geometry, width, height, digest, data) = match encoded {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => return Ok(failed(format!("Image encode failed: {err}"))),
        Err(_) => return Ok(failed("Image encoder unavailable")),
    };
    header.observation_id = Some(id);
    *last = Some(SentView {
        id,
        geometry: geometry.clone(),
        digest,
    });
    let Some(data) = data else {
        return Ok(tool_result(
            json!({"status":"unchanged","observation_id":id,"envelope":header}),
            false,
        ));
    };
    let mut meta = geometry;
    meta["width"] = json!(width);
    meta["height"] = json!(height);
    meta["observation_id"] = json!(id);
    meta["envelope"] = json!(header);
    if let Some(action) = action {
        meta["action"] = action;
    }
    Ok(json!({
        "content": [
            {"type": "text", "text": meta.to_string()},
            {"type": "image", "mimeType": "image/jpeg", "data": data},
        ],
        "isError": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contains_key(value: &Value, needle: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(needle) || map.values().any(|entry| contains_key(entry, needle))
            }
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, needle)),
            _ => false,
        }
    }

    #[test]
    fn tool_schemas_avoid_one_of_and_keep_action_wire_compatibility() {
        let list = tools();
        assert!(!contains_key(&list, "oneOf"));
        let act = list
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "desktop_act")
            .unwrap();
        let action = &act["inputSchema"]["properties"]["action"];
        assert_eq!(action["type"], "object");
        let props = action["properties"].as_object().unwrap();
        for key in [
            "text", "key", "hold", "look", "click", "move", "drag", "scroll", "inspect", "wait",
            "circle", "box", "arrow", "label",
        ] {
            assert!(props.contains_key(key), "missing action schema key {key}");
        }
        assert_eq!(props["click"]["properties"]["button"]["type"], "string");
        assert!(
            params::<Act>(json!({
                "action": {
                    "click": {
                        "target": {"point": {"x": 0.5, "y": 0.5}},
                        "button": "left",
                        "count": 1
                    }
                }
            }))
            .is_ok()
        );
        assert!(
            params::<Act>(json!({
                "action": {
                    "circle": {"center": {"x": 0.25, "y": 0.25}, "radius_px": 10.0}
                }
            }))
            .is_ok()
        );
        assert!(params::<Act>(json!({"action": "stop"})).is_ok());
        assert!(params::<Act>(json!({"action": "clear"})).is_ok());
    }

    #[test]
    fn capture_arguments_preserve_monitor_and_resolution() {
        let capture = capture_params(json!({"monitor_id":"right", "max_size":[640, 360]})).unwrap();
        assert_eq!(capture.monitor_id.as_deref(), Some("right"));
        assert_eq!(capture.max_size, Some((640, 360)));
    }

    #[test]
    fn semantic_update_accepts_the_frozen_wire_format_and_rejects_a_remote_confirmation() {
        let update = json!({"semantic_action":{
            "intent":"focus_window", "target":"Notes", "expected_effect":"Notes has focus"
        }});
        let args: Act = params(json!({"update":update})).unwrap();
        assert!(
            matches!(args.update, Some(Update::SemanticAction { target, .. }) if target == "Notes")
        );
        assert!(params::<Act>(json!({"update":update, "confirm":true})).is_err());
    }
}
