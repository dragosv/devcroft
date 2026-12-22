use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

use fake_llm::protocol::Protocol;
use fake_llm::scenario::{ExpectedAuth, Rule, RuleResponse, Scenario, ScriptedToolCall};
use fake_llm::server::{ServerConfig, spawn_server};
use rustls::pki_types::{CertificateDer, ServerName};

fn scratch(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/dc-fllm-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn plain_post(port: u16, path: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

fn tls_post(port: u16, ca_pem: &[u8], headers: &[(&str, &str)], body: &str) -> String {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    for cert_pem in extract_der_certs(ca_pem) {
        roots.add(cert_pem).unwrap();
    }
    let cfg = Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let server_name = ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(cfg, server_name).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    let mut req = format!("POST /v1/chat/completions HTTP/1.1\r\nHost: localhost:{port}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    tls.write_all(req.as_bytes()).unwrap();
    tls.flush().unwrap();
    let mut resp = Vec::new();
    let _ = tls.read_to_end(&mut resp);
    String::from_utf8_lossy(&resp).into_owned()
}

fn extract_der_certs(pem_bytes: &[u8]) -> Vec<CertificateDer<'static>> {
    // Minimal PEM CERTIFICATE decoder using base64 alphabet (avoids extra dev-deps).
    let text = String::from_utf8_lossy(pem_bytes);
    let mut out = Vec::new();
    let mut inside = false;
    let mut b64 = String::new();
    for line in text.lines() {
        let l = line.trim();
        if l == "-----BEGIN CERTIFICATE-----" {
            inside = true;
            b64.clear();
        } else if l == "-----END CERTIFICATE-----" {
            inside = false;
            out.push(CertificateDer::from(decode_b64(&b64)));
        } else if inside {
            b64.push_str(l);
        }
    }
    out
}

fn decode_b64(input: &str) -> Vec<u8> {
    let val = |c: u8| -> u8 {
        match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => 0,
        }
    };
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0]);
        let b = val(chunk[1]);
        let c = val(chunk[2]);
        let d = val(chunk[3]);
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            out.push((b << 4) | (c >> 2));
        }
        if chunk[3] != b'=' {
            out.push((c << 6) | d);
        }
    }
    out
}

#[test]
fn openai_content_matching_sse_streaming_and_recording() {
    let dir = scratch("sse");
    let record_out = dir.join("transcript.json");
    let scenario = Scenario {
        protocol: Protocol::OpenAiChatCompletions,
        expected_auth: Some(ExpectedAuth {
            header: "Authorization".into(),
            expected_value: "Bearer sk-real-synthetic".into(),
            forbidden_values: vec!["sk-placeholder-bad".into()],
        }),
        forbidden_in_prompt: vec!["TOP_SECRET_VALUE".into()],
        rules: vec![
            Rule {
                id: "turn2-after-edit".into(),
                method: None,
                path_prefix: None,
                match_contains: vec![],
                match_last_role: Some("tool".into()),
                match_last_tool_name: Some("edit_file".into()),
                match_last_tool_output_contains: Some("edited ok".into()),
                expected_tools: vec!["edit_file".into()],
                response: RuleResponse::Text {
                    content: "ALL_DONE".into(),
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
            Rule {
                id: "turn1-edit".into(),
                method: None,
                path_prefix: None,
                match_contains: vec!["fix bug".into()],
                match_last_role: Some("user".into()),
                match_last_tool_name: None,
                match_last_tool_output_contains: None,
                expected_tools: vec!["edit_file".into()],
                response: RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "call_1".into(),
                        name: "edit_file".into(),
                        arguments: serde_json::json!({"path": "lib.rs"}),
                    }],
                },
                sse_chunk_delay_ms: None,
                abort_after_chunks: None,
            },
        ],
    };

    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: None,
        record_out: Some(record_out.clone()),
        plain_http: true,
    })
    .unwrap();

    let tools =
        r#"[{"type":"function","function":{"name":"edit_file","parameters":{"type":"object"}}}]"#;
    let body1 = format!(
        r#"{{"model":"gpt-4o","stream":true,"tools":{tools},"messages":[{{"role":"user","content":"please fix bug"}}]}}"#
    );
    let r1 = plain_post(
        handle.port,
        "/v1/chat/completions",
        &[("Authorization", "Bearer sk-real-synthetic")],
        &body1,
    );
    assert!(r1.starts_with("HTTP/1.1 200 OK"), "{r1}");
    assert!(r1.contains("text/event-stream"), "{r1}");
    assert!(r1.contains("chat.completion.chunk"), "{r1}");
    assert!(r1.contains("edit_file"), "{r1}");
    assert!(r1.contains("data: [DONE]"), "{r1}");

    let body2 = format!(
        r#"{{"model":"gpt-4o","stream":false,"tools":{tools},"messages":[{{"role":"user","content":"please fix bug"}},{{"role":"assistant","tool_calls":[{{"id":"call_1","type":"function","function":{{"name":"edit_file","arguments":"{{}}"}}}}]}},{{"role":"tool","tool_call_id":"call_1","content":"edited ok"}}]}}"#
    );
    let r2 = plain_post(
        handle.port,
        "/v1/chat/completions",
        &[("Authorization", "Bearer sk-real-synthetic")],
        &body2,
    );
    assert!(r2.starts_with("HTTP/1.1 200 OK"), "{r2}");
    assert!(r2.contains("ALL_DONE"), "{r2}");

    let transcript = handle.shutdown();
    assert!(
        transcript.violations.is_empty(),
        "{:?}",
        transcript.violations
    );
    assert_eq!(transcript.requests.len(), 2);
    assert_eq!(
        transcript.requests[0].matched_rule.as_deref(),
        Some("turn1-edit")
    );
    assert_eq!(
        transcript.requests[1].matched_rule.as_deref(),
        Some("turn2-after-edit")
    );
    assert!(record_out.is_file());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_placeholder_auth_unexpected_request_and_prompt_secret() {
    let dir = scratch("viol");
    let ca_out = dir.join("ca.pem");
    let scenario = Scenario {
        protocol: Protocol::OpenAiChatCompletions,
        expected_auth: Some(ExpectedAuth {
            header: "Authorization".into(),
            expected_value: "Bearer sk-real".into(),
            forbidden_values: vec!["sk-placeholder".into()],
        }),
        forbidden_in_prompt: vec!["RAW_HOST_SECRET".into()],
        rules: vec![Rule {
            id: "only-known".into(),
            method: None,
            path_prefix: None,
            match_contains: vec!["known prompt".into()],
            match_last_role: None,
            match_last_tool_name: None,
            match_last_tool_output_contains: None,
            expected_tools: vec![],
            response: RuleResponse::Text {
                content: "ok".into(),
            },
            sse_chunk_delay_ms: None,
            abort_after_chunks: None,
        }],
    };

    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: Some(ca_out.clone()),
        record_out: None,
        plain_http: false,
    })
    .unwrap();
    let ca_pem = fs::read(&ca_out).unwrap();

    // Placeholder leaked -> 401 + violation
    let bad_auth = tls_post(
        handle.port,
        &ca_pem,
        &[("Authorization", "Bearer sk-placeholder")],
        r#"{"model":"m","messages":[{"role":"user","content":"known prompt"}]}"#,
    );
    assert!(bad_auth.starts_with("HTTP/1.1 401"), "{bad_auth}");

    // Unknown prompt -> 400 + violation
    let unknown = tls_post(
        handle.port,
        &ca_pem,
        &[("Authorization", "Bearer sk-real")],
        r#"{"model":"m","messages":[{"role":"user","content":"something unexpected"}]}"#,
    );
    assert!(unknown.starts_with("HTTP/1.1 400"), "{unknown}");

    // Secret leaked in prompt -> 400 + violation
    let leaked_prompt = tls_post(
        handle.port,
        &ca_pem,
        &[("Authorization", "Bearer sk-real")],
        r#"{"model":"m","messages":[{"role":"user","content":"known prompt RAW_HOST_SECRET"}]}"#,
    );
    assert!(leaked_prompt.starts_with("HTTP/1.1 400"), "{leaked_prompt}");

    let transcript = handle.shutdown();
    let kinds: Vec<&str> = transcript
        .violations
        .iter()
        .map(|v| v.kind.as_str())
        .collect();
    assert!(kinds.contains(&"forbidden-auth-value"), "{kinds:?}");
    assert!(kinds.contains(&"unexpected-request"), "{kinds:?}");
    assert!(kinds.contains(&"secret-in-prompt"), "{kinds:?}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn handles_client_cancellation_mid_sse_stream_cleanly() {
    let scenario = Scenario {
        protocol: Protocol::OpenAiChatCompletions,
        expected_auth: None,
        forbidden_in_prompt: vec![],
        rules: vec![Rule {
            id: "slow-stream".into(),
            method: None,
            path_prefix: None,
            match_contains: vec!["stream".into()],
            match_last_role: None,
            match_last_tool_name: None,
            match_last_tool_output_contains: None,
            expected_tools: vec![],
            response: RuleResponse::Text {
                content: "abcdefghij".into(),
            },
            sse_chunk_delay_ms: Some(15),
            abort_after_chunks: None,
        }],
    };
    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: None,
        record_out: None,
        plain_http: true,
    })
    .unwrap();

    let mut s = TcpStream::connect(("127.0.0.1", handle.port)).unwrap();
    let body =
        r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"stream please"}]}"#;
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        handle.port,
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).unwrap();
    assert!(n > 0);
    drop(s); // cancel mid-stream

    let transcript = handle.shutdown();
    assert!(transcript.violations.is_empty());
    assert_eq!(transcript.requests.len(), 1);
}

/// `add-claude-agent-recipe` 2.3: Anthropic Messages. A first turn answers
/// with a streamed `tool_use` block, the `tool_result` that comes back is
/// matched like an OpenAI tool message, and the last turn is a JSON text
/// message.
#[test]
fn anthropic_messages_tool_use_sse_and_tool_result_matching() {
    let rule = |id: &str, last_role: &str, tool: Option<&str>, out: Option<&str>, response| Rule {
        id: id.into(),
        method: None,
        path_prefix: Some("/v1/messages".into()),
        match_contains: vec![],
        match_last_role: Some(last_role.into()),
        match_last_tool_name: tool.map(Into::into),
        match_last_tool_output_contains: out.map(Into::into),
        expected_tools: vec!["Write".into()],
        response,
        sse_chunk_delay_ms: None,
        abort_after_chunks: None,
    };
    let scenario = Scenario {
        protocol: Protocol::AnthropicMessages,
        expected_auth: Some(ExpectedAuth {
            header: "x-api-key".into(),
            expected_value: "sk-ant-synthetic".into(),
            forbidden_values: vec![],
        }),
        forbidden_in_prompt: vec![],
        rules: vec![
            rule(
                "after-write",
                "tool",
                Some("Write"),
                Some("created"),
                RuleResponse::Text {
                    content: "ALL_DONE".into(),
                },
            ),
            rule(
                "write",
                "user",
                None,
                None,
                RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "toolu_1".into(),
                        name: "Write".into(),
                        arguments: serde_json::json!({"file_path": "a.txt", "content": "hi"}),
                    }],
                },
            ),
        ],
    };
    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: None,
        record_out: None,
        plain_http: true,
    })
    .unwrap();
    let auth = [("x-api-key", "sk-ant-synthetic")];
    let tools = r#"[{"name":"Write","input_schema":{"type":"object"}}]"#;

    let body1 = format!(
        r#"{{"model":"claude-x","stream":true,"tools":{tools},"messages":[{{"role":"user","content":"write a.txt"}}]}}"#
    );
    let r1 = plain_post(handle.port, "/v1/messages?beta=true", &auth, &body1);
    assert!(r1.starts_with("HTTP/1.1 200 OK"), "{r1}");
    assert!(r1.contains("text/event-stream"), "{r1}");
    for event in [
        "event: message_start",
        "event: content_block_start",
        "\"type\":\"tool_use\"",
        "\"input_json_delta\"",
        "event: content_block_stop",
        "\"stop_reason\":\"tool_use\"",
        "event: message_stop",
    ] {
        assert!(r1.contains(event), "{event} missing: {r1}");
    }
    // The partial JSON pieces join into the scripted input.
    let joined: String = r1
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<serde_json::Value>(d).ok())
        .filter_map(|v| v["delta"]["partial_json"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&joined).unwrap(),
        serde_json::json!({"file_path": "a.txt", "content": "hi"})
    );

    let body2 = format!(
        r#"{{"model":"claude-x","stream":false,"tools":{tools},"messages":[{{"role":"user","content":"write a.txt"}},{{"role":"assistant","content":[{{"type":"tool_use","id":"toolu_1","name":"Write","input":{{}}}}]}},{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":[{{"type":"text","text":"File created"}}]}}]}},{{"role":"system","content":[{{"type":"text","text":"env"}}]}}]}}"#
    );
    let r2 = plain_post(handle.port, "/v1/messages", &auth, &body2);
    assert!(r2.starts_with("HTTP/1.1 200 OK"), "{r2}");
    assert!(r2.contains("\"type\":\"message\""), "{r2}");
    assert!(r2.contains("ALL_DONE"), "{r2}");
    assert!(r2.contains("\"stop_reason\":\"end_turn\""), "{r2}");

    let transcript = handle.shutdown();
    assert!(
        transcript.violations.is_empty(),
        "{:?}",
        transcript.violations
    );
    let rules: Vec<_> = transcript
        .requests
        .iter()
        .map(|r| r.matched_rule.as_deref())
        .collect();
    assert_eq!(rules, [Some("write"), Some("after-write")]);
}

#[test]
fn openai_responses_function_and_custom_tool_calls_and_output_matching() {
    let rule = |id: &str, last_role: &str, tool: Option<&str>, out: Option<&str>, response| Rule {
        id: id.into(),
        method: None,
        path_prefix: Some("/v1/responses".into()),
        match_contains: vec![],
        match_last_role: Some(last_role.into()),
        match_last_tool_name: tool.map(Into::into),
        match_last_tool_output_contains: out.map(Into::into),
        expected_tools: vec!["exec_command".into()],
        response,
        sse_chunk_delay_ms: None,
        abort_after_chunks: None,
    };
    let call = |id: &str, name: &str, arguments| ScriptedToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    };
    let scenario = Scenario {
        protocol: Protocol::OpenAiResponses,
        expected_auth: Some(ExpectedAuth {
            header: "authorization".into(),
            expected_value: "Bearer sk-synthetic".into(),
            forbidden_values: vec![],
        }),
        forbidden_in_prompt: vec![],
        rules: vec![
            rule(
                "done",
                "tool",
                Some("exec_command"),
                Some("CHECK-PASSED"),
                RuleResponse::Text {
                    content: "ALL_DONE".into(),
                },
            ),
            rule(
                "check",
                "tool",
                Some("apply_patch"),
                None,
                RuleResponse::ToolCalls {
                    calls: vec![call(
                        "call_2",
                        "exec_command",
                        serde_json::json!({"cmd": "grep -q hi a.txt && echo CHECK-PASSED"}),
                    )],
                },
            ),
            rule(
                "patch",
                "user",
                None,
                None,
                RuleResponse::ToolCalls {
                    calls: vec![call(
                        "call_1",
                        "apply_patch",
                        serde_json::json!(
                            "*** Begin Patch\n*** Add File: a.txt\n+hi\n*** End Patch\n"
                        ),
                    )],
                },
            ),
        ],
    };
    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: None,
        record_out: None,
        plain_http: true,
    })
    .unwrap();
    let auth = [("Authorization", "Bearer sk-synthetic")];
    let tools = r#"[{"type":"function","name":"exec_command","parameters":{"type":"object"}},{"type":"custom","name":"apply_patch","format":{"type":"grammar"}}]"#;
    let events = |r: &str| -> Vec<serde_json::Value> {
        r.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    };

    // A string `input` is one user prompt; the freeform tool comes back as a
    // `custom_tool_call` whose `input` is the scripted string.
    let body1 = format!(r#"{{"model":"gpt-x","stream":true,"tools":{tools},"input":"add a.txt"}}"#);
    let r1 = plain_post(handle.port, "/v1/responses", &auth, &body1);
    assert!(r1.starts_with("HTTP/1.1 200 OK"), "{r1}");
    assert!(r1.contains("text/event-stream"), "{r1}");
    let ev1 = events(&r1);
    let kinds: Vec<&str> = ev1.iter().filter_map(|e| e["type"].as_str()).collect();
    assert_eq!(
        kinds,
        [
            "response.created",
            "response.output_item.done",
            "response.completed"
        ]
    );
    assert!(r1.contains("event: response.completed"), "{r1}");
    assert_eq!(ev1[1]["item"]["type"], "custom_tool_call");
    assert_eq!(ev1[1]["item"]["call_id"], "call_1");
    assert!(
        ev1[1]["item"]["input"]
            .as_str()
            .unwrap()
            .contains("*** Add File: a.txt")
    );
    assert_eq!(ev1[2]["response"]["id"], "resp_fakellm");

    // After the patch's output, a `function_call` whose arguments are a JSON string.
    let body2 = format!(
        r#"{{"model":"gpt-x","stream":true,"tools":{tools},"input":[{{"type":"message","role":"user","content":[{{"type":"input_text","text":"add a.txt"}}]}},{{"type":"custom_tool_call","call_id":"call_1","name":"apply_patch","input":"..."}},{{"type":"custom_tool_call_output","call_id":"call_1","output":"Success. Updated: A a.txt"}}]}}"#
    );
    let ev2 = events(&plain_post(handle.port, "/v1/responses", &auth, &body2));
    assert_eq!(ev2[1]["item"]["type"], "function_call");
    assert_eq!(ev2[1]["item"]["name"], "exec_command");
    let args: serde_json::Value =
        serde_json::from_str(ev2[1]["item"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args["cmd"], "grep -q hi a.txt && echo CHECK-PASSED");

    // A structured output's `content` is matched; a non-streamed reply is one
    // `response` object.
    let body3 = format!(
        r#"{{"model":"gpt-x","stream":false,"tools":{tools},"input":[{{"type":"function_call","call_id":"call_2","name":"exec_command","arguments":"{{}}"}},{{"type":"function_call_output","call_id":"call_2","output":{{"content":"CHECK-PASSED\n","success":true}}}}]}}"#
    );
    let r3 = plain_post(handle.port, "/v1/responses", &auth, &body3);
    assert!(r3.starts_with("HTTP/1.1 200 OK"), "{r3}");
    assert!(r3.contains("\"object\":\"response\""), "{r3}");
    assert!(r3.contains("\"output_text\""), "{r3}");
    assert!(r3.contains("ALL_DONE"), "{r3}");

    let transcript = handle.shutdown();
    assert!(
        transcript.violations.is_empty(),
        "{:?}",
        transcript.violations
    );
    let rules: Vec<_> = transcript
        .requests
        .iter()
        .map(|r| r.matched_rule.as_deref())
        .collect();
    assert_eq!(rules, [Some("patch"), Some("check"), Some("done")]);
}

#[test]
fn openai_responses_namespaced_additional_tools_and_streamed_text() {
    let rule = |id: &str, last_role: &str, tool: Option<&str>, response| Rule {
        id: id.into(),
        method: None,
        path_prefix: Some("/v1/responses".into()),
        match_contains: vec![],
        match_last_role: Some(last_role.into()),
        match_last_tool_name: tool.map(Into::into),
        match_last_tool_output_contains: None,
        expected_tools: vec!["functions.exec".into()],
        response,
        sse_chunk_delay_ms: None,
        abort_after_chunks: None,
    };
    let scenario = Scenario {
        protocol: Protocol::OpenAiResponses,
        expected_auth: None,
        forbidden_in_prompt: vec![],
        rules: vec![
            rule(
                "done",
                "tool",
                Some("functions.exec"),
                RuleResponse::Text {
                    content: "ALL_DONE".into(),
                },
            ),
            rule(
                "exec",
                "user",
                None,
                RuleResponse::ToolCalls {
                    calls: vec![ScriptedToolCall {
                        id: "call_js".into(),
                        name: "functions.exec".into(),
                        arguments: serde_json::json!("text(1)"),
                    }],
                },
            ),
        ],
    };
    let handle = spawn_server(ServerConfig {
        scenario_path: None,
        scenario,
        port_file: None,
        ca_out: None,
        record_out: None,
        plain_http: true,
    })
    .unwrap();
    let events = |r: &str| -> Vec<serde_json::Value> {
        r.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    };
    let tools = r#"{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"functions","tools":[{"type":"custom","name":"exec","format":{"type":"grammar"}},{"type":"function","name":"wait","parameters":{"type":"object"}}]}]}"#;

    // A namespace member comes back with `namespace` and its own `name`.
    let body1 = format!(
        r#"{{"model":"gpt-x","stream":true,"input":[{tools},{{"type":"message","role":"user","content":[{{"type":"input_text","text":"go"}}]}},{{"type":"configuration_update","reasoning":{{"effort":"low"}}}}]}}"#
    );
    let ev1 = events(&plain_post(handle.port, "/v1/responses", &[], &body1));
    assert_eq!(ev1[1]["item"]["type"], "custom_tool_call");
    assert_eq!(ev1[1]["item"]["namespace"], "functions");
    assert_eq!(ev1[1]["item"]["name"], "exec");
    assert_eq!(ev1[1]["item"]["input"], "text(1)");

    // Its output is matched by the qualified name; streamed text is announced
    // by `output_item.added` before its deltas.
    let body2 = format!(
        r#"{{"model":"gpt-x","stream":true,"input":[{tools},{{"type":"custom_tool_call","call_id":"call_js","namespace":"functions","name":"exec","input":"text(1)"}},{{"type":"custom_tool_call_output","call_id":"call_js","output":[{{"type":"input_text","text":"1"}}]}},{{"type":"configuration_update","reasoning":{{"effort":"low"}}}}]}}"#
    );
    let ev2 = events(&plain_post(handle.port, "/v1/responses", &[], &body2));
    let kinds: Vec<&str> = ev2.iter().filter_map(|e| e["type"].as_str()).collect();
    assert_eq!(
        kinds,
        [
            "response.created",
            "response.output_item.added",
            "response.output_text.delta",
            "response.output_text.delta",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let text: String = ev2.iter().filter_map(|e| e["delta"].as_str()).collect();
    assert_eq!(text, "ALL_DONE");
    assert_eq!(ev2[4]["item"]["content"][0]["text"], "ALL_DONE");

    let transcript = handle.shutdown();
    assert!(
        transcript.violations.is_empty(),
        "{:?}",
        transcript.violations
    );
    let rules: Vec<_> = transcript
        .requests
        .iter()
        .map(|r| r.matched_rule.as_deref())
        .collect();
    assert_eq!(rules, [Some("exec"), Some("done")]);
}
