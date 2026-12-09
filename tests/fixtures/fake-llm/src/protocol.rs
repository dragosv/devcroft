use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::scenario::ScriptedToolCall;

/// Wire protocol spoken by a `fake-llm` scenario.
///
/// `OpenAiChatCompletions` is implemented completely here (`POST /v1/chat/completions`,
/// `/chat/completions`, plus auxiliary `RawJson` rules such as `GET /v1/models`).
/// `AnthropicMessages` keeps explicit protocol-level hook points so
/// `add-claude-agent-recipe` can plug in Messages JSON/SSE without changing the
/// matcher, header assertions or transcript recorder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    #[default]
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedModelRequest {
    pub model: Option<String>,
    pub stream: bool,
    pub tool_names: Vec<String>,
    pub tool_schemas: Vec<Value>,
    pub messages: Vec<Value>,
    pub last_role: Option<String>,
    pub last_tool_name: Option<String>,
    pub last_tool_output: Option<String>,
}

pub fn parse_model_request(protocol: Protocol, body: &str) -> Result<ParsedModelRequest, String> {
    if body.trim().is_empty() {
        return Ok(ParsedModelRequest::default());
    }
    let v: Value = serde_json::from_str(body).map_err(|e| format!("invalid JSON body: {e}"))?;
    match protocol {
        Protocol::OpenAiChatCompletions => Ok(parse_openai_request(&v)),
        Protocol::AnthropicMessages => Ok(parse_anthropic_stub(&v)),
    }
}

fn parse_openai_request(v: &Value) -> ParsedModelRequest {
    let model = v.get("model").and_then(Value::as_str).map(str::to_owned);
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let tool_schemas = v
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_names: Vec<String> = tool_schemas
        .iter()
        .filter_map(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .collect();

    let messages = v
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let last_msg = messages.last();
    let last_role = last_msg
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let (last_tool_name, last_tool_output) = if last_role.as_deref() == Some("tool") {
        let output = last_msg
            .and_then(|m| m.get("content"))
            .map(value_text_summary);
        let call_id = last_msg
            .and_then(|m| m.get("tool_call_id"))
            .and_then(Value::as_str);
        let name_from_explicit = last_msg
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let name_from_history = call_id.and_then(|cid| find_tool_name_by_call_id(&messages, cid));
        (name_from_explicit.or(name_from_history), output)
    } else {
        (None, None)
    };

    ParsedModelRequest {
        model,
        stream,
        tool_names,
        tool_schemas,
        messages,
        last_role,
        last_tool_name,
        last_tool_output,
    }
}

fn parse_anthropic_stub(v: &Value) -> ParsedModelRequest {
    // Structural hook for `add-claude-agent-recipe`: Anthropic Messages shares
    // top-level `model`, `stream`, `tools` and `messages`, with `tool_result`
    // content blocks in `user` messages instead of `role = "tool"`.
    let model = v.get("model").and_then(Value::as_str).map(str::to_owned);
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let tool_schemas = v
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_names: Vec<String> = tool_schemas
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let messages = v
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let last_role = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    ParsedModelRequest {
        model,
        stream,
        tool_names,
        tool_schemas,
        messages,
        last_role,
        last_tool_name: None,
        last_tool_output: None,
    }
}

fn find_tool_name_by_call_id(messages: &[Value], call_id: &str) -> Option<String> {
    for msg in messages.iter().rev() {
        let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            if call.get("id").and_then(Value::as_str) == Some(call_id)
                && let Some(name) = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
            {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn value_text_summary(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn format_openai_text_json(model: &str, content: &str) -> Value {
    json!({
        "id": "chatcmpl-fakellm",
        "object": "chat.completion",
        "created": 1_700_000_000u64,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
            },
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15,
        }
    })
}

pub fn format_openai_tool_calls_json(model: &str, calls: &[ScriptedToolCall]) -> Value {
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|c| {
            let args = match &c.arguments {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            json!({
                "id": c.id,
                "type": "function",
                "function": {
                    "name": c.name,
                    "arguments": args,
                }
            })
        })
        .collect();
    json!({
        "id": "chatcmpl-fakellm",
        "object": "chat.completion",
        "created": 1_700_000_000u64,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": Value::Null,
                "tool_calls": tool_calls,
            },
            "finish_reason": "tool_calls",
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "total_tokens": 15,
        }
    })
}

pub fn format_openai_text_sse(model: &str, content: &str) -> Vec<String> {
    let mut frames = Vec::new();
    frames.push(sse_data(&json!({
        "id": "chatcmpl-fakellm",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000u64,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": "" },
            "finish_reason": Value::Null,
        }]
    })));
    let mid = content.len() / 2;
    let split = content
        .char_indices()
        .find(|(i, _)| *i >= mid)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    let parts = if split > 0 && split < content.len() {
        vec![&content[..split], &content[split..]]
    } else {
        vec![content]
    };
    for part in parts {
        frames.push(sse_data(&json!({
            "id": "chatcmpl-fakellm",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000u64,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "content": part },
                "finish_reason": Value::Null,
            }]
        })));
    }
    frames.push(sse_data(&json!({
        "id": "chatcmpl-fakellm",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000u64,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop",
        }]
    })));
    frames.push("data: [DONE]\n\n".to_owned());
    frames
}

pub fn format_openai_tool_calls_sse(model: &str, calls: &[ScriptedToolCall]) -> Vec<String> {
    let mut frames = Vec::new();
    frames.push(sse_data(&json!({
        "id": "chatcmpl-fakellm",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000u64,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": Value::Null },
            "finish_reason": Value::Null,
        }]
    })));
    for (idx, call) in calls.iter().enumerate() {
        let args = match &call.arguments {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let half = args.len() / 2;
        let split = args
            .char_indices()
            .find(|(i, _)| *i >= half)
            .map(|(i, _)| i)
            .unwrap_or(args.len());
        let (first_args, second_args) = if split > 0 && split < args.len() {
            (&args[..split], Some(&args[split..]))
        } else {
            (args.as_str(), None)
        };
        frames.push(sse_data(&json!({
            "id": "chatcmpl-fakellm",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000u64,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": idx,
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": first_args,
                        }
                    }]
                },
                "finish_reason": Value::Null,
            }]
        })));
        if let Some(tail) = second_args {
            frames.push(sse_data(&json!({
                "id": "chatcmpl-fakellm",
                "object": "chat.completion.chunk",
                "created": 1_700_000_000u64,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": idx,
                            "function": {
                                "arguments": tail,
                            }
                        }]
                    },
                    "finish_reason": Value::Null,
                }]
            })));
        }
    }
    frames.push(sse_data(&json!({
        "id": "chatcmpl-fakellm",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000u64,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls",
        }]
    })));
    frames.push("data: [DONE]\n\n".to_owned());
    frames
}

fn sse_data(v: &Value) -> String {
    format!("data: {v}\n\n")
}
