use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::scenario::ScriptedToolCall;

/// Wire protocol spoken by a `fake-llm` scenario.
///
/// `OpenAiChatCompletions`: `POST /v1/chat/completions` and `/chat/completions`,
/// plus auxiliary `RawJson` rules such as `GET /v1/models`.
/// `AnthropicMessages`: `POST /v1/messages` (rules name the path with
/// `path_prefix`), JSON and SSE, text and `tool_use` content blocks
/// (`add-claude-agent-recipe` 2.3). A `user` message whose content carries a
/// `tool_result` block is reported as `last_role = "tool"`, so the matcher
/// treats both protocols' tool results alike; trailing `system` messages
/// are skipped.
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
        Protocol::AnthropicMessages => Ok(parse_anthropic_request(&v)),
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

fn parse_anthropic_request(v: &Value) -> ParsedModelRequest {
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
    // Claude Code 2.1.332 ends `messages` with a `system` message (its
    // environment block); the turn being answered is the last other one.
    let last = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) != Some("system"));
    let mut last_role = last
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    // The last `tool_result` block of the last message, if any.
    let tool_result = last
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks
                .iter()
                .rev()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        });
    let (last_tool_name, last_tool_output) = match tool_result {
        Some(block) => {
            last_role = Some("tool".to_owned());
            let id = block.get("tool_use_id").and_then(Value::as_str);
            let name = id.and_then(|id| find_tool_use_name(&messages, id));
            let output = block.get("content").map(anthropic_text);
            (name, output)
        }
        None => (None, None),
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

/// The name of the `tool_use` block with `id` in an assistant message.
fn find_tool_use_name(messages: &[Value], id: &str) -> Option<String> {
    messages
        .iter()
        .rev()
        .filter_map(|m| m.get("content").and_then(Value::as_array))
        .flatten()
        .find(|b| {
            b.get("type").and_then(Value::as_str) == Some("tool_use")
                && b.get("id").and_then(Value::as_str) == Some(id)
        })
        .and_then(|b| b.get("name").and_then(Value::as_str))
        .map(str::to_owned)
}

/// A `tool_result`'s content: a string, or the text of its text blocks.
fn anthropic_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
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

fn anthropic_tool_input(arguments: &Value) -> Value {
    match arguments {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        other => other.clone(),
    }
}

fn anthropic_message(model: &str, content: Value, stop_reason: &str) -> Value {
    json!({
        "id": "msg_fakellm",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": { "input_tokens": 1, "output_tokens": 1 },
    })
}

pub fn format_anthropic_text_json(model: &str, content: &str) -> Value {
    anthropic_message(
        model,
        json!([{ "type": "text", "text": content }]),
        "end_turn",
    )
}

pub fn format_anthropic_tool_use_json(model: &str, calls: &[ScriptedToolCall]) -> Value {
    let blocks: Vec<Value> = calls
        .iter()
        .map(|c| {
            json!({
                "type": "tool_use",
                "id": c.id,
                "name": c.name,
                "input": anthropic_tool_input(&c.arguments),
            })
        })
        .collect();
    anthropic_message(model, Value::Array(blocks), "tool_use")
}

fn sse_event(event: &str, v: &Value) -> String {
    format!("event: {event}\ndata: {v}\n\n")
}

fn anthropic_stream(model: &str, blocks: Vec<Vec<String>>, stop_reason: &str) -> Vec<String> {
    let mut start = anthropic_message(model, json!([]), "end_turn");
    start["stop_reason"] = Value::Null;
    let mut frames = vec![sse_event(
        "message_start",
        &json!({ "type": "message_start", "message": start }),
    )];
    for block in blocks {
        frames.extend(block);
    }
    frames.push(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
            "usage": { "output_tokens": 1 },
        }),
    ));
    frames.push(sse_event(
        "message_stop",
        &json!({ "type": "message_stop" }),
    ));
    frames
}

/// Two halves of `s`, split on a character boundary near the middle.
fn halves(s: &str) -> Vec<&str> {
    let mid = s.len() / 2;
    let split = s
        .char_indices()
        .find(|(i, _)| *i >= mid)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    if split > 0 && split < s.len() {
        vec![&s[..split], &s[split..]]
    } else {
        vec![s]
    }
}

pub fn format_anthropic_text_sse(model: &str, content: &str) -> Vec<String> {
    let mut block = vec![sse_event(
        "content_block_start",
        &json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" },
        }),
    )];
    for part in halves(content) {
        block.push(sse_event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": part },
            }),
        ));
    }
    block.push(sse_event(
        "content_block_stop",
        &json!({ "type": "content_block_stop", "index": 0 }),
    ));
    anthropic_stream(model, vec![block], "end_turn")
}

pub fn format_anthropic_tool_use_sse(model: &str, calls: &[ScriptedToolCall]) -> Vec<String> {
    let blocks = calls
        .iter()
        .enumerate()
        .map(|(index, c)| {
            let input = anthropic_tool_input(&c.arguments).to_string();
            let mut block = vec![sse_event(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use", "id": c.id, "name": c.name, "input": {},
                    },
                }),
            )];
            for part in halves(&input) {
                block.push(sse_event(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "input_json_delta", "partial_json": part },
                    }),
                ));
            }
            block.push(sse_event(
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": index }),
            ));
            block
        })
        .collect();
    anthropic_stream(model, blocks, "tool_use")
}
