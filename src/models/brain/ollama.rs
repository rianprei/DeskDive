//! Ollama's native /api/chat stream uses NDJSON and object-valued arguments.
//! Older servers omit tool IDs. Give control a local ID and reply by tool name.
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    ModelError, ProfileConfig,
    chat::{Call, Reply},
    transport::invalid_response,
};

/// Map the profile's thinking flags to Ollama's native `think` field.
/// `thinking = false` wins; otherwise `reasoning_effort` selects a level.
pub(super) fn think(profile: &ProfileConfig) -> Result<Option<Value>, ModelError> {
    if profile.thinking == Some(false) {
        return Ok(Some(json!(false)));
    }
    if let Some(level) = profile
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|level| !level.is_empty())
    {
        let normalized = level.to_ascii_lowercase();
        return match normalized.as_str() {
            "none" => Ok(Some(json!(false))),
            "low" | "medium" | "high" => Ok(Some(json!(normalized))),
            _ => Err(ModelError::Config(
                "Ollama reasoning_effort must be one of low, medium, high, none".into(),
            )),
        };
    }
    Ok((profile.thinking == Some(true)).then_some(json!(true)))
}

/// Ollama serves its native routes under `/api`. Accept the server root
/// (`https://ollama.com`) or an endpoint that already names that prefix
/// (`https://ollama.com/api`) without requesting `/api/api/chat`.
pub(super) fn server_root(endpoint: &str) -> &str {
    endpoint
        .trim_end_matches('/')
        .strip_suffix("/api")
        .unwrap_or(endpoint)
}

pub(super) fn absorb(reply: &mut Reply, record: &Value) -> Result<bool, ModelError> {
    let message = &record["message"];
    if let Some(text) = message["content"].as_str() {
        reply.text.push_str(text);
    }
    if let Some(thinking) = message["thinking"].as_str() {
        reply.reasoning.get_or_insert_default().push_str(thinking);
    }
    if let Some(calls) = message["tool_calls"].as_array() {
        for call in calls {
            let function = &call["function"];
            let id = call["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let name = function["name"]
                .as_str()
                .ok_or_else(invalid_response)?
                .to_owned();
            let arguments = function["arguments"].to_string();
            let index = reply.calls.len() as u64;
            reply.calls.insert(
                index,
                Call {
                    id,
                    name,
                    arguments,
                    extra_content: None,
                },
            );
        }
    }
    if record["done_reason"] == "length" {
        return Err(ModelError::Protocol("Incomplete Ollama response".into()));
    }
    record["done"].as_bool().ok_or_else(invalid_response)
}

pub(super) fn assistant(reply: &Reply) -> Result<Value, ModelError> {
    let mut message = json!({"role":"assistant","content":reply.text});
    if let Some(thinking) = &reply.reasoning {
        message["thinking"] = json!(thinking);
    }
    if !reply.calls.is_empty() {
        let mut calls = Vec::new();
        for call in reply.calls.values() {
            calls.push(json!({"function":{"name":call.name,"arguments":call.args()?}}));
        }
        message["tool_calls"] = Value::Array(calls);
    }
    Ok(message)
}

pub(in crate::models) fn usage(record: &Value) -> Value {
    json!({"input_tokens":record["prompt_eval_count"],"output_tokens":record["eval_count"]})
}

#[cfg(test)]
mod tests {
    use super::server_root;

    #[test]
    fn an_api_suffix_resolves_to_the_server_root() {
        for (endpoint, root) in [
            ("https://ollama.com/api", "https://ollama.com"),
            ("https://ollama.com/api/", "https://ollama.com"),
            ("http://127.0.0.1:11434/api", "http://127.0.0.1:11434"),
            ("http://gpu.lan/ollama/api", "http://gpu.lan/ollama"),
            ("https://ollama.com", "https://ollama.com"),
            ("http://127.0.0.1:11434", "http://127.0.0.1:11434"),
            ("https://ollama.com/api/chat", "https://ollama.com/api/chat"),
            ("http://host/v1", "http://host/v1"),
            ("http://myapi", "http://myapi"),
        ] {
            assert_eq!(server_root(endpoint), root, "{endpoint}");
        }
    }
}
