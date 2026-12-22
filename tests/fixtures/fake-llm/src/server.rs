use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::PrivateKeyDer;

use crate::protocol::{
    ParsedModelRequest, Protocol, format_anthropic_text_json, format_anthropic_text_sse,
    format_anthropic_tool_use_json, format_anthropic_tool_use_sse, format_openai_text_json,
    format_openai_text_sse, format_openai_tool_calls_json, format_openai_tool_calls_sse,
    format_responses_text_json, format_responses_text_sse, format_responses_tool_calls_json,
    format_responses_tool_calls_sse, parse_model_request,
};
use crate::scenario::{
    ExpectedAuth, RecordedRequest, Rule, RuleResponse, Scenario, Transcript, Violation, match_rule,
};

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub scenario_path: Option<PathBuf>,
    pub scenario: Scenario,
    pub port_file: Option<PathBuf>,
    pub ca_out: Option<PathBuf>,
    pub record_out: Option<PathBuf>,
    pub plain_http: bool,
}

pub struct ServerHandle {
    pub port: u16,
    pub ca_path: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    active_handlers: Arc<AtomicUsize>,
    transcript: Arc<Mutex<Transcript>>,
    record_out: Option<PathBuf>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ServerHandle {
    pub fn transcript(&self) -> Transcript {
        self.transcript.lock().unwrap().clone()
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn shutdown(mut self) -> Transcript {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.active_handlers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let transcript = self.transcript();
        if let Some(path) = &self.record_out {
            let _ = write_atomic(path, &serde_json::to_vec_pretty(&transcript).unwrap());
        }
        transcript
    }
}

pub fn spawn_server(cfg: ServerConfig) -> io::Result<ServerHandle> {
    let tls_config = if cfg.plain_http {
        None
    } else {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (server_cfg, ca_pem) = build_tls_config()?;
        if let Some(ca_out) = &cfg.ca_out {
            write_atomic(ca_out, ca_pem.as_bytes())?;
        }
        Some(Arc::new(server_cfg))
    };

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    if let Some(port_file) = &cfg.port_file {
        write_atomic(port_file, format!("{port}\n").as_bytes())?;
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let active_handlers = Arc::new(AtomicUsize::new(0));
    let transcript = Arc::new(Mutex::new(Transcript::default()));
    let state = Arc::new(SharedState {
        scenario: cfg.scenario,
        transcript: Arc::clone(&transcript),
        record_out: cfg.record_out.clone(),
        shutdown: Arc::clone(&shutdown),
    });
    if let Some(path) = &cfg.record_out {
        let snap = transcript.lock().unwrap().clone();
        write_atomic(path, &serde_json::to_vec_pretty(&snap).unwrap())?;
    }

    let shutdown_loop = Arc::clone(&shutdown);
    let active_loop = Arc::clone(&active_handlers);
    let join = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if shutdown_loop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = stream else {
                continue;
            };
            if shutdown_loop.load(Ordering::SeqCst) {
                break;
            }
            let state = Arc::clone(&state);
            let tls_config = tls_config.clone();
            let active = Arc::clone(&active_loop);
            active.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                handle_connection(stream, tls_config, state);
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    Ok(ServerHandle {
        port,
        ca_path: cfg.ca_out,
        shutdown,
        active_handlers,
        transcript,
        record_out: cfg.record_out,
        join: Some(join),
    })
}

struct SharedState {
    scenario: Scenario,
    transcript: Arc<Mutex<Transcript>>,
    record_out: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
}

fn build_tls_config() -> io::Result<(rustls::ServerConfig, String)> {
    let ca_key = KeyPair::generate().map_err(io::Error::other)?;
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).map_err(io::Error::other)?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).map_err(io::Error::other)?;
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().map_err(io::Error::other)?;
    let leaf = CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
        .map_err(io::Error::other)?
        .signed_by(&leaf_key, &issuer)
        .map_err(io::Error::other)?;

    let key_der = PrivateKeyDer::try_from(leaf_key.serialize_der()).map_err(io::Error::other)?;
    let server_cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], key_der)
        .map_err(io::Error::other)?;
    Ok((server_cfg, ca.pem()))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn handle_connection(
    stream: TcpStream,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    state: Arc<SharedState>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    if let Some(cfg) = tls_config {
        let Ok(conn) = rustls::ServerConnection::new(cfg) else {
            return;
        };
        let mut tls = rustls::StreamOwned::new(conn, stream);
        process_http(&mut tls, &state);
        tls.conn.send_close_notify();
        let _ = tls.flush();
    } else {
        let mut plain = stream;
        process_http(&mut plain, &state);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

fn read_http_request(io: &mut impl Read) -> io::Result<Option<HttpRequest>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match io.read(&mut byte) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated headers",
                ));
            }
            Ok(1) => {
                buf.push(byte[0]);
                if buf.len() > 256 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "header too large",
                    ));
                }
            }
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }

    let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body_bytes = if is_chunked {
        read_chunked_body(io)?
    } else if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        let mut body = vec![0u8; len];
        io.read_exact(&mut body)?;
        body
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    }))
}

fn read_chunked_body(io: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = Vec::new();
        let mut b = [0u8; 1];
        loop {
            io.read_exact(&mut b)?;
            size_line.push(b[0]);
            if size_line.ends_with(b"\r\n") {
                break;
            }
        }
        let line_str = String::from_utf8_lossy(&size_line[..size_line.len() - 2]);
        let size_hex = line_str.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        if chunk_len == 0 {
            // Read trailing CRLF (or trailer lines ending with CRLFCRLF).
            let mut tail = Vec::new();
            loop {
                io.read_exact(&mut b)?;
                tail.push(b[0]);
                if tail == b"\r\n" || tail.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            break;
        }
        let mut chunk = vec![0u8; chunk_len];
        io.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        io.read_exact(&mut crlf)?;
    }
    Ok(out)
}

fn check_auth(
    sequence: usize,
    headers: &BTreeMap<String, String>,
    expected: &ExpectedAuth,
) -> Vec<Violation> {
    let mut violations = Vec::new();
    let header_key = expected.header.to_ascii_lowercase();
    let actual = headers.get(&header_key).map(String::as_str);

    for (k, v) in headers {
        for forbidden in &expected.forbidden_values {
            if !forbidden.is_empty() && v.contains(forbidden.as_str()) {
                violations.push(Violation {
                    sequence,
                    kind: "forbidden-auth-value".to_owned(),
                    detail: format!("header {k} contained forbidden value"),
                });
            }
        }
    }

    match actual {
        None => violations.push(Violation {
            sequence,
            kind: "missing-auth".to_owned(),
            detail: format!("missing required auth header {}", expected.header),
        }),
        Some(val) if val != expected.expected_value => violations.push(Violation {
            sequence,
            kind: "unexpected-auth-value".to_owned(),
            detail: format!(
                "header {} did not match expected synthetic value",
                expected.header
            ),
        }),
        Some(_) => {}
    }

    violations
}

fn process_http(io: &mut impl ReadWrite, state: &SharedState) {
    let Ok(Some(req)) = read_http_request(io) else {
        return;
    };

    if req.method.eq_ignore_ascii_case("POST") && req.path == "/__fake_llm/shutdown" {
        let snap = {
            let guard = state.transcript.lock().unwrap();
            serde_json::to_string(&*guard).unwrap_or_else(|_| "{}".to_owned())
        };
        let _ = write_json_response(io, 200, &snap);
        state.shutdown.store(true, Ordering::SeqCst);
        return;
    }

    let parsed = match parse_model_request(state.scenario.protocol, &req.body) {
        Ok(p) => p,
        Err(err) => {
            let seq = record_entry(
                state,
                &req,
                &Default::default(),
                None,
                400,
                vec![Violation {
                    sequence: 0,
                    kind: "invalid-json".to_owned(),
                    detail: err.clone(),
                }],
            );
            let _ = write_json_response(
                io,
                400,
                &serde_json::json!({ "error": err, "sequence": seq }).to_string(),
            );
            return;
        }
    };

    let mut pending_violations = Vec::new();
    let next_seq = {
        let guard = state.transcript.lock().unwrap();
        guard.requests.len() + 1
    };

    if let Some(auth) = &state.scenario.expected_auth {
        pending_violations.extend(check_auth(next_seq, &req.headers, auth));
    }
    for forbidden in &state.scenario.forbidden_in_prompt {
        if !forbidden.is_empty() && req.body.contains(forbidden.as_str()) {
            pending_violations.push(Violation {
                sequence: next_seq,
                kind: "secret-in-prompt".to_owned(),
                detail: "forbidden string appeared in request body".to_owned(),
            });
        }
    }

    let matched = match_rule(&state.scenario, &req.method, &req.path, &req.body, &parsed);

    if let Some(rule) = matched {
        for expected_tool in &rule.expected_tools {
            if !parsed.tool_names.iter().any(|n| n == expected_tool) {
                pending_violations.push(Violation {
                    sequence: next_seq,
                    kind: "missing-expected-tool".to_owned(),
                    detail: format!(
                        "rule {} expected tool schema {expected_tool:?}, saw {:?}",
                        rule.id, parsed.tool_names
                    ),
                });
            }
        }
    } else {
        pending_violations.push(Violation {
            sequence: next_seq,
            kind: "unexpected-request".to_owned(),
            detail: format!("no rule matched {} {}", req.method, req.path),
        });
    }

    if !pending_violations.is_empty() {
        let auth_failed = pending_violations.iter().any(|v| {
            matches!(
                v.kind.as_str(),
                "missing-auth" | "unexpected-auth-value" | "forbidden-auth-value"
            )
        });
        let status = if auth_failed { 401 } else { 400 };
        let body = serde_json::json!({
            "error": pending_violations,
        })
        .to_string();
        let _ = write_json_response(io, status, &body);
        record_entry(
            state,
            &req,
            &parsed,
            matched.map(|r| r.id.clone()),
            status,
            pending_violations,
        );
        return;
    }

    let rule = matched.expect("checked non-empty violations above when None");
    let model = parsed.model.as_deref().unwrap_or("fake-llm-model");

    match &rule.response {
        RuleResponse::RawJson { status, body } => {
            record_entry(
                state,
                &req,
                &parsed,
                Some(rule.id.clone()),
                *status,
                Vec::new(),
            );
            let _ = write_json_response(io, *status, &body.to_string());
        }
        RuleResponse::Text { .. } | RuleResponse::ToolCalls { .. } => {
            record_entry(state, &req, &parsed, Some(rule.id.clone()), 200, Vec::new());
            send_model_response(io, state.scenario.protocol, model, rule, &parsed);
        }
    }
}

fn send_model_response(
    io: &mut impl Write,
    protocol: Protocol,
    model: &str,
    rule: &Rule,
    parsed: &ParsedModelRequest,
) {
    let tools = parsed.tool_schemas.as_slice();
    if parsed.stream {
        let chunks = match (&rule.response, protocol) {
            (RuleResponse::Text { content }, Protocol::OpenAiChatCompletions) => {
                format_openai_text_sse(model, content)
            }
            (RuleResponse::ToolCalls { calls }, Protocol::OpenAiChatCompletions) => {
                format_openai_tool_calls_sse(model, calls)
            }
            (RuleResponse::Text { content }, Protocol::AnthropicMessages) => {
                format_anthropic_text_sse(model, content)
            }
            (RuleResponse::ToolCalls { calls }, Protocol::AnthropicMessages) => {
                format_anthropic_tool_use_sse(model, calls)
            }
            (RuleResponse::Text { content }, Protocol::OpenAiResponses) => {
                format_responses_text_sse(content)
            }
            (RuleResponse::ToolCalls { calls }, Protocol::OpenAiResponses) => {
                format_responses_tool_calls_sse(calls, tools)
            }
            (RuleResponse::RawJson { .. }, _) => unreachable!(),
        };
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        if io.write_all(head).is_err() || io.flush().is_err() {
            return;
        }
        for (idx, chunk) in chunks.iter().enumerate() {
            if let Some(limit) = rule.abort_after_chunks
                && idx >= limit
            {
                break;
            }
            if let Some(delay) = rule.sse_chunk_delay_ms {
                std::thread::sleep(Duration::from_millis(delay));
            }
            if io.write_all(chunk.as_bytes()).is_err() || io.flush().is_err() {
                // Client cancelled mid-stream; exit cleanly without panic.
                break;
            }
        }
    } else {
        let body = match (&rule.response, protocol) {
            (RuleResponse::Text { content }, Protocol::OpenAiChatCompletions) => {
                format_openai_text_json(model, content)
            }
            (RuleResponse::ToolCalls { calls }, Protocol::OpenAiChatCompletions) => {
                format_openai_tool_calls_json(model, calls)
            }
            (RuleResponse::Text { content }, Protocol::AnthropicMessages) => {
                format_anthropic_text_json(model, content)
            }
            (RuleResponse::ToolCalls { calls }, Protocol::AnthropicMessages) => {
                format_anthropic_tool_use_json(model, calls)
            }
            (RuleResponse::Text { content }, Protocol::OpenAiResponses) => {
                format_responses_text_json(model, content)
            }
            (RuleResponse::ToolCalls { calls }, Protocol::OpenAiResponses) => {
                format_responses_tool_calls_json(model, calls, tools)
            }
            (RuleResponse::RawJson { .. }, _) => unreachable!(),
        };
        let _ = write_json_response(io, 200, &body.to_string());
    }
}

fn record_entry(
    state: &SharedState,
    req: &HttpRequest,
    parsed: &crate::protocol::ParsedModelRequest,
    matched_rule: Option<String>,
    status: u16,
    mut violations: Vec<Violation>,
) -> usize {
    let (seq, snap) = {
        let mut guard = state.transcript.lock().unwrap();
        let seq = guard.requests.len() + 1;
        for v in &mut violations {
            v.sequence = seq;
        }
        guard.requests.push(RecordedRequest {
            sequence: seq,
            method: req.method.clone(),
            path: req.path.clone(),
            headers: req.headers.clone(),
            tool_schemas: parsed.tool_schemas.clone(),
            messages: parsed.messages.clone(),
            raw_body: req.body.clone(),
            matched_rule,
            status,
        });
        guard.violations.extend(violations);
        (seq, guard.clone())
    };
    if let Some(path) = &state.record_out {
        let _ = write_atomic(path, &serde_json::to_vec_pretty(&snap).unwrap());
    }
    seq
}

fn write_json_response(io: &mut impl Write, status: u16, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        501 => "Not Implemented",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    io.write_all(resp.as_bytes())?;
    io.flush()
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}
