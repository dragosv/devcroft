//! Proves both directions of the broker test hook (`add-agent-packages` 0.4):
//! - Without `test-support`, `DEVCROFT_TEST_BROKER_UPSTREAM` and
//!   `DEVCROFT_TEST_BROKER_CA` are ignored completely and never reach a fake
//!   upstream.
//! - With `test-support`, both redirect a brokered route to `fake-llm`,
//!   delivering the synthetic key and never the placeholder.

#[cfg(not(feature = "test-support"))]
mod default_build {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    use devcroft::proxy::{BrokerRoute, broker_phantom, server};

    fn start_sentinel_tls(ca_path: &PathBuf) -> (u16, mpsc::Receiver<String>) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();
        std::fs::write(ca_path, ca.pem()).unwrap();

        let cfg = std::sync::Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let tx = tx.clone();
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                        return;
                    };
                    let mut tls = rustls::StreamOwned::new(conn, stream);
                    let mut buf = [0u8; 2048];
                    let n = tls.read(&mut buf).unwrap_or(0);
                    let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                });
            }
        });
        (port, rx)
    }

    #[test]
    fn default_build_ignores_broker_test_hooks_and_never_reaches_fake_upstream() {
        let pid = std::process::id();
        let ca_path = PathBuf::from(format!("/tmp/dc-hook-default-ca-{pid}.pem"));
        let log_path = PathBuf::from(format!("/tmp/dc-hook-default-proxy-{pid}.log"));
        let (fake_port, rx) = start_sentinel_tls(&ca_path);

        let route_decl = BrokerRoute {
            prefix: "broker0".into(),
            host: "invalid.test".into(),
            header: "Authorization".into(),
            env: "OPENAI_API_KEY".into(),
            placeholder: Some("sk-phantom-{}".into()),
            tls_ca: None,
            value: String::new(),
        };

        let secret_var = format!("DEVCROFT_HOOK_DEFAULT_KEY_{pid}");
        // SAFETY: unique env var name scoped to this single-test binary.
        unsafe {
            std::env::set_var(&secret_var, "sk-synthetic-should-not-redirect");
            std::env::set_var(
                "DEVCROFT_TEST_BROKER_UPSTREAM",
                format!("https://localhost:{fake_port}"),
            );
            std::env::set_var("DEVCROFT_TEST_BROKER_CA", &ca_path);
        }

        let compiled_route = server::broker_route(&route_decl, &secret_var);
        assert_eq!(compiled_route.upstream, "https://invalid.test");
        assert!(compiled_route.tls_ca.is_none());

        std::fs::write(&log_path, "").unwrap();
        let token = format!("tok-default-{pid}");
        let proxy = server::start(
            vec!["invalid.test".into()],
            log_path.clone(),
            token.clone(),
            None,
            vec![compiled_route],
        )
        .unwrap();

        let phantom = broker_phantom(&token, Some("sk-phantom-{}")).unwrap();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", proxy.port)).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let body = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#;
        let req = format!(
            "POST /broker0/v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
             Authorization: Bearer {phantom}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            proxy.port,
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            !resp_str.starts_with("HTTP/1.1 200"),
            "default build unexpectedly succeeded against invalid.test: {resp_str}"
        );
        assert!(
            rx.recv_timeout(Duration::from_millis(400)).is_err(),
            "default build redirected broker traffic to DEVCROFT_TEST_BROKER_UPSTREAM"
        );

        proxy.shutdown();
        let _ = std::fs::remove_file(&ca_path);
        let _ = std::fs::remove_file(&log_path);
    }
}

#[cfg(feature = "test-support")]
mod test_support_build {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use devcroft::proxy::{BrokerRoute, broker_phantom, server};

    fn fixtures_manifest() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("Cargo.toml")
    }

    fn build_fake_llm() -> PathBuf {
        let manifest = fixtures_manifest();
        let status = Command::new("cargo")
            .args([
                "build",
                "--offline",
                "--manifest-path",
                manifest.to_str().unwrap(),
                "--bin",
                "fake-llm",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "cargo build fake-llm failed");
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("target")
            .join("debug")
            .join("fake-llm")
    }

    #[test]
    fn test_support_build_delivers_synthetic_key_never_placeholder_to_fake_llm() {
        let pid = std::process::id();
        let dir = PathBuf::from(format!("/tmp/dc-hook-ts-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let fake_bin = build_fake_llm();
        let token = format!("tok-ts-{pid}");
        let phantom = broker_phantom(&token, Some("sk-phantom-{}")).unwrap();
        let synthetic_key = "sk-synthetic-broker-key-04";

        let scenario_path = dir.join("scenario.json");
        let port_file = dir.join("port.txt");
        let ca_out = dir.join("ca.pem");
        let record_out = dir.join("transcript.json");
        let log_path = dir.join("proxy.log");

        let scenario = serde_json::json!({
            "protocol": "openai-chat-completions",
            "expected_auth": {
                "header": "Authorization",
                "expected_value": format!("Bearer {synthetic_key}"),
                "forbidden_values": [phantom, token],
            },
            "forbidden_in_prompt": [],
            "rules": [{
                "id": "stream-tool-call",
                "match_contains": ["edit main"],
                "expected_tools": ["edit_file"],
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "call_04",
                        "name": "edit_file",
                        "arguments": {"path": "src/main.rs"}
                    }]
                }
            }]
        });
        fs::write(
            &scenario_path,
            serde_json::to_vec_pretty(&scenario).unwrap(),
        )
        .unwrap();

        let mut child = Command::new(&fake_bin)
            .args([
                "--scenario",
                scenario_path.to_str().unwrap(),
                "--port-file",
                port_file.to_str().unwrap(),
                "--ca-out",
                ca_out.to_str().unwrap(),
                "--record-out",
                record_out.to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let fake_port: u16 = loop {
            if port_file.is_file() {
                if let Ok(text) = fs::read_to_string(&port_file)
                    && let Ok(p) = text.trim().parse()
                {
                    break p;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for fake-llm port"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        let secret_var = format!("DEVCROFT_HOOK_TS_KEY_{pid}");
        // SAFETY: unique env vars scoped to this single-test binary.
        unsafe {
            std::env::set_var(&secret_var, synthetic_key);
            std::env::set_var(
                "DEVCROFT_TEST_BROKER_UPSTREAM",
                format!("https://localhost:{fake_port}"),
            );
            std::env::set_var("DEVCROFT_TEST_BROKER_CA", &ca_out);
        }

        let route = server::broker_route(
            &BrokerRoute {
                prefix: "broker0".into(),
                host: "api.openai.com".into(),
                header: "Authorization".into(),
                env: "OPENAI_API_KEY".into(),
                placeholder: Some("sk-phantom-{}".into()),
                tls_ca: None,
                value: String::new(),
            },
            &secret_var,
        );
        assert_eq!(route.upstream, format!("https://localhost:{fake_port}"));
        assert_eq!(
            route.tls_ca.as_deref(),
            Some(ca_out.to_string_lossy().as_ref())
        );

        fs::write(&log_path, "").unwrap();
        let proxy = server::start(
            vec!["api.openai.com".into()],
            log_path.clone(),
            token.clone(),
            None,
            vec![route],
        )
        .unwrap();

        let mut s = TcpStream::connect(("127.0.0.1", proxy.port)).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let body = serde_json::json!({
            "model": "gpt-4o",
            "stream": true,
            "tools": [{"type": "function", "function": {"name": "edit_file", "parameters": {"type": "object"}}}],
            "messages": [{"role": "user", "content": "please edit main"}]
        })
        .to_string();
        let req = format!(
            "POST /broker0/v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
             Authorization: Bearer {phantom}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            proxy.port,
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 200 OK"), "{resp_str}");
        assert!(resp_str.contains("data: "), "{resp_str}");
        assert!(resp_str.contains("edit_file"), "{resp_str}");
        assert!(resp_str.contains("data: [DONE]"), "{resp_str}");

        // Ask fake-llm to shut down cleanly and check exit status + transcript.
        let shutdown_resp = {
            let mut s2 = TcpStream::connect(("127.0.0.1", proxy.port)).unwrap();
            let req2 = format!(
                "POST /broker0/__fake_llm/shutdown HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                 Authorization: Bearer {phantom}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                proxy.port
            );
            s2.write_all(req2.as_bytes()).unwrap();
            let mut out = Vec::new();
            let _ = s2.read_to_end(&mut out);
            String::from_utf8_lossy(&out).into_owned()
        };
        assert!(
            shutdown_resp.starts_with("HTTP/1.1 200 OK"),
            "shutdown failed: {shutdown_resp}"
        );
        let child_status = child.wait().unwrap();
        assert!(
            child_status.success(),
            "fake-llm exited with {child_status}"
        );

        let transcript: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&record_out).unwrap()).unwrap();
        assert_eq!(transcript["violations"].as_array().unwrap().len(), 0);
        let reqs = transcript["requests"].as_array().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0]["headers"]["authorization"].as_str(),
            Some(format!("Bearer {synthetic_key}").as_str())
        );

        let proxy_log = fs::read_to_string(&log_path).unwrap();
        assert!(!proxy_log.contains(synthetic_key));

        proxy.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
