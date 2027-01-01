//! Integration tests for `add-ux-diagnostics-phase3`:
//! - D1: persisted network topology (`private_namespace`, `shared_loopback`,
//!   legacy `unknown`) and structured endpoints separating grant, reachability,
//!   `listener = "not_probed"`, and readiness without guessing URL schemes
//! - D2: `status --wait` distinguishing `no_services`, `started_no_probe`,
//!   `ready`, `failed`, `supervisor_unreachable`, and `timeout`
//! - D3: `logs --follow` (`-f`) with explicit truncate, inode-recreate,
//!   partial-line buffering with `--service`, invalid UTF-8 bytes, missing
//!   initial source refusal, and removed-source clean exit.
//!
//! Runs with no external provider and no kernel sandbox dependency, so it never
//! self-skips.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use devcroft::keeper::protocol::{self, Frame, QueryResult};
use devcroft::lifecycle::{KEEPER_PROTOCOL_VERSION, Meta, ServicePortBinding, StatePaths};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Harness {
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl Harness {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from("/tmp").join(format!("du3-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("h");
        let project = root.join("p");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let root = root.canonicalize().unwrap();
        let home = home.canonicalize().unwrap();
        let project = project.canonicalize().unwrap();
        Self {
            root,
            home,
            project,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_devcroft"));
        cmd.current_dir(&self.project)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn state_dir(&self, sandbox: &str) -> PathBuf {
        self.home.join(".local/share/devcroft").join(sandbox)
    }

    fn write_manifest(&self, content: &str) {
        std::fs::write(self.project.join("devcroft.toml"), content).unwrap();
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn sample_meta(project_root: &Path) -> Meta {
    serde_json::from_value(serde_json::json!({
        "project_root": project_root.to_string_lossy(),
        "env_fingerprint": "fp-1",
        "resolved_backend": "process",
        "keeper_protocol_version": KEEPER_PROTOCOL_VERSION,
        "provider": "nix",
    }))
    .unwrap()
}

fn write_meta_for(h: &Harness, sandbox: &str, meta: &Meta) -> StatePaths {
    let dir = h.state_dir(sandbox);
    std::fs::create_dir_all(&dir).unwrap();
    let paths = StatePaths::in_dir(dir);
    std::fs::write(&paths.meta, serde_json::to_vec_pretty(meta).unwrap()).unwrap();
    paths
}

#[cfg(target_os = "linux")]
fn current_process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    fields.get(19)?.parse::<u64>().ok()
}

#[cfg(not(target_os = "linux"))]
fn current_process_start_time(_pid: u32) -> Option<u64> {
    Some(0)
}

fn spawn_mock_keeper(paths: &StatePaths) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let listener = UnixListener::bind(&paths.socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let pid = std::process::id();
    let start_time = current_process_start_time(pid).unwrap();
    std::fs::write(&paths.pidfile, format!("{pid} {start_time}\n")).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !stop_c.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    if let Ok(Frame::Query) = protocol::read_frame(&mut stream) {
                        let _ = protocol::write_frame(
                            &mut stream,
                            &Frame::QueryResult(QueryResult {
                                uptime_secs: 12,
                                sessions: vec![],
                            }),
                        );
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (stop, handle)
}

fn spawn_mock_supervisor(
    socket_path: &Path,
    responses: Vec<String>,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    std::fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let idx = AtomicUsize::new(0);
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !stop_c.load(Ordering::Relaxed) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut req = [0u8; 512];
                    let _ = stream.read(&mut req);
                    let i = idx.fetch_add(1, Ordering::Relaxed);
                    let body = &responses[i.min(responses.len() - 1)];
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(http.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (stop, handle)
}

// =========================================================================
// D1: Persisted topology & structured endpoints
// =========================================================================

#[test]
fn status_endpoints_separate_grant_topology_listener_and_readiness_without_guessing_urls() {
    let h = Harness::new("ep");
    h.write_manifest("[sandbox]\nname = \"ep-sbx\"\n[env]\nprovider = \"nix\"\n");

    let mut meta = sample_meta(&h.project);
    meta.network_isolated = Some(true);
    meta.declared_ports = vec![3000];
    meta.declared_services = vec!["postgres".to_string()];
    meta.service_port_bindings = vec![ServicePortBinding {
        service: "postgres".to_string(),
        var: Some("PGPORT".to_string()),
        port: 5432,
        source: "service_port".to_string(),
    }];
    let paths = write_meta_for(&h, "ep-sbx", &meta);
    let (stop_k, k_handle) = spawn_mock_keeper(&paths);
    let svc_sock = devcroft::services::socket_path(&h.project, "ep-sbx");
    let (stop_s, s_handle) = spawn_mock_supervisor(
        &svc_sock,
        vec![
            r#"{"data":[{"name":"postgres","status":"Running","is_running":true,"exit_code":0,"pid":1234,"has_ready_probe":true,"is_ready":"Ready"}]}"#.to_string(),
        ],
    );

    let out = h.run(&["status", "--json"]);
    stop_k.store(true, Ordering::Relaxed);
    stop_s.store(true, Ordering::Relaxed);
    k_handle.join().unwrap();
    s_handle.join().unwrap();

    assert_eq!(out.status.code(), Some(0));
    let raw = String::from_utf8(out.stdout).unwrap();
    assert!(
        !raw.contains("http://"),
        "must not guess URL scheme:\n{raw}"
    );
    assert!(
        !raw.contains("postgres://"),
        "must not guess URL scheme:\n{raw}"
    );
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["recorded"]["topology"], "private_namespace");
    let eps = v["recorded"]["endpoints"].as_array().unwrap();
    assert_eq!(eps.len(), 2);
    assert_eq!(eps[0]["port"], 3000);
    assert_eq!(eps[0]["source"], "declared_port");
    assert_eq!(eps[0]["reachability"], "namespace_local_via_ssh_tunnel");
    assert_eq!(eps[0]["listener"], "not_probed");
    assert_eq!(
        eps[0]["tunnel_hint"],
        "ssh -L <local>:127.0.0.1:3000 -N ep-sbx.devcroft"
    );

    assert_eq!(eps[1]["port"], 5432);
    assert_eq!(eps[1]["service"], "postgres");
    assert_eq!(eps[1]["listener"], "not_probed");
    assert_eq!(eps[1]["service_health"], "running");
    assert_eq!(eps[1]["service_readiness"], "ready");
    assert_eq!(
        eps[1]["tunnel_hint"],
        "ssh -L <local>:127.0.0.1:5432 -N ep-sbx.devcroft"
    );

    // Shared loopback vs legacy unknown topology.
    let h2 = Harness::new("ep2");
    h2.write_manifest("[sandbox]\nname = \"ep2-sbx\"\n[env]\nprovider = \"nix\"\n");
    let mut legacy = sample_meta(&h2.project);
    legacy.network_isolated = None;
    legacy.declared_ports = vec![8080];
    let paths2 = write_meta_for(&h2, "ep2-sbx", &legacy);
    let (stop_k2, k_handle2) = spawn_mock_keeper(&paths2);

    let out2 = h2.run(&["status", "--json"]);
    stop_k2.store(true, Ordering::Relaxed);
    k_handle2.join().unwrap();

    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(v2["recorded"]["topology"], "unknown");
    assert_eq!(v2["recorded"]["endpoints"][0]["reachability"], "unknown");
    assert!(v2["recorded"]["endpoints"][0].get("tunnel_hint").is_none());
}

// =========================================================================
// D2: status --wait
// =========================================================================

#[test]
fn status_wait_distinguishes_no_services_started_no_probe_ready_failed_unreachable_and_timeout() {
    // 1. no_services (exit 0)
    let h_none = Harness::new("w0");
    h_none.write_manifest("[sandbox]\nname = \"w0-sbx\"\n[env]\nprovider = \"nix\"\n");
    let meta0 = sample_meta(&h_none.project);
    let _p0 = write_meta_for(&h_none, "w0-sbx", &meta0);
    let out0 = h_none.run(&["status", "--wait", "--json"]);
    assert_eq!(out0.status.code(), Some(0));
    let v0: serde_json::Value = serde_json::from_slice(&out0.stdout).unwrap();
    assert_eq!(v0["wait"]["outcome"], "no_services");

    // 2. supervisor_unreachable when keeper is stopped and services are declared (exit 5)
    let h_unreach = Harness::new("w1");
    h_unreach.write_manifest("[sandbox]\nname = \"w1-sbx\"\n[env]\nprovider = \"nix\"\n");
    let mut meta1 = sample_meta(&h_unreach.project);
    meta1.declared_services = vec!["db".to_string()];
    let _p1 = write_meta_for(&h_unreach, "w1-sbx", &meta1);
    let out1 = h_unreach.run(&["status", "--wait", "--timeout", "1", "--json"]);
    assert_eq!(out1.status.code(), Some(5));
    let v1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(v1["wait"]["outcome"], "supervisor_unreachable");

    // 3. started_no_probe (exit 0, explicitly distinct from ready)
    let h_np = Harness::new("w2");
    h_np.write_manifest("[sandbox]\nname = \"w2-sbx\"\n[env]\nprovider = \"nix\"\n");
    let mut meta2 = sample_meta(&h_np.project);
    meta2.declared_services = vec!["api".to_string()];
    let p2 = write_meta_for(&h_np, "w2-sbx", &meta2);
    let (sk2, kh2) = spawn_mock_keeper(&p2);
    let (ss2, sh2) = spawn_mock_supervisor(
        &devcroft::services::socket_path(&h_np.project, "w2-sbx"),
        vec![
            r#"{"data":[{"name":"api","status":"Running","is_running":true,"exit_code":0,"pid":10,"has_ready_probe":false}]}"#.to_string(),
        ],
    );
    let out2 = h_np.run(&["status", "--wait", "--timeout", "3", "--json"]);
    sk2.store(true, Ordering::Relaxed);
    ss2.store(true, Ordering::Relaxed);
    kh2.join().unwrap();
    sh2.join().unwrap();
    assert_eq!(out2.status.code(), Some(0));
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(v2["wait"]["outcome"], "started_no_probe");

    // 4. ready after transitioning from Not Ready -> Ready (exit 0)
    let h_rdy = Harness::new("w3");
    h_rdy.write_manifest("[sandbox]\nname = \"w3-sbx\"\n[env]\nprovider = \"nix\"\n");
    let mut meta3 = sample_meta(&h_rdy.project);
    meta3.declared_services = vec!["db".to_string()];
    let p3 = write_meta_for(&h_rdy, "w3-sbx", &meta3);
    let (sk3, kh3) = spawn_mock_keeper(&p3);
    let (ss3, sh3) = spawn_mock_supervisor(
        &devcroft::services::socket_path(&h_rdy.project, "w3-sbx"),
        vec![
            r#"{"data":[{"name":"db","status":"Running","is_running":true,"exit_code":0,"pid":11,"has_ready_probe":true,"is_ready":"Not Ready"}]}"#.to_string(),
            r#"{"data":[{"name":"db","status":"Running","is_running":true,"exit_code":0,"pid":11,"has_ready_probe":true,"is_ready":"Ready"}]}"#.to_string(),
        ],
    );
    let out3 = h_rdy.run(&["status", "--wait", "--timeout", "5", "--json"]);
    sk3.store(true, Ordering::Relaxed);
    ss3.store(true, Ordering::Relaxed);
    kh3.join().unwrap();
    sh3.join().unwrap();
    assert_eq!(out3.status.code(), Some(0));
    let v3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(v3["wait"]["outcome"], "ready");

    // 5. failed service (exit 1)
    let h_fail = Harness::new("w4");
    h_fail.write_manifest("[sandbox]\nname = \"w4-sbx\"\n[env]\nprovider = \"nix\"\n");
    let mut meta4 = sample_meta(&h_fail.project);
    meta4.declared_services = vec!["db".to_string()];
    let p4 = write_meta_for(&h_fail, "w4-sbx", &meta4);
    let (sk4, kh4) = spawn_mock_keeper(&p4);
    let (ss4, sh4) = spawn_mock_supervisor(
        &devcroft::services::socket_path(&h_fail.project, "w4-sbx"),
        vec![
            r#"{"data":[{"name":"db","status":"Completed","is_running":false,"exit_code":7,"pid":0,"has_ready_probe":true,"is_ready":"Not Ready"}]}"#.to_string(),
        ],
    );
    let out4 = h_fail.run(&["status", "--wait", "--timeout", "3", "--json"]);
    sk4.store(true, Ordering::Relaxed);
    ss4.store(true, Ordering::Relaxed);
    kh4.join().unwrap();
    sh4.join().unwrap();
    assert_eq!(out4.status.code(), Some(1));
    let v4: serde_json::Value = serde_json::from_slice(&out4.stdout).unwrap();
    assert_eq!(v4["wait"]["outcome"], "failed");

    // 6. timeout while Not Ready (exit 1)
    let h_to = Harness::new("w5");
    h_to.write_manifest("[sandbox]\nname = \"w5-sbx\"\n[env]\nprovider = \"nix\"\n");
    let mut meta5 = sample_meta(&h_to.project);
    meta5.declared_services = vec!["db".to_string()];
    let p5 = write_meta_for(&h_to, "w5-sbx", &meta5);
    let (sk5, kh5) = spawn_mock_keeper(&p5);
    let (ss5, sh5) = spawn_mock_supervisor(
        &devcroft::services::socket_path(&h_to.project, "w5-sbx"),
        vec![
            r#"{"data":[{"name":"db","status":"Running","is_running":true,"exit_code":0,"pid":12,"has_ready_probe":true,"is_ready":"Not Ready"}]}"#.to_string(),
        ],
    );
    let out5 = h_to.run(&["status", "--wait", "--timeout", "1", "--json"]);
    sk5.store(true, Ordering::Relaxed);
    ss5.store(true, Ordering::Relaxed);
    kh5.join().unwrap();
    sh5.join().unwrap();
    assert_eq!(out5.status.code(), Some(1));
    let v5: serde_json::Value = serde_json::from_slice(&out5.stdout).unwrap();
    assert_eq!(v5["wait"]["outcome"], "timeout");
}

// =========================================================================
// D3: logs --follow
// =========================================================================

#[test]
fn logs_follow_handles_missing_source_partial_lines_invalid_bytes_truncate_recreate_and_removal() {
    let h = Harness::new("flog");
    let mut meta = sample_meta(&h.project);
    meta.declared_services = vec!["db".to_string(), "api".to_string()];
    let paths = write_meta_for(&h, "flog-sbx", &meta);
    std::fs::write(&paths.log, "keeper started\n").unwrap();

    // Missing initial service log refuses immediately (exit 5), never falls back.
    let missing = h.run(&["logs", "flog-sbx", "--service", "db", "--follow"]);
    assert_eq!(missing.status.code(), Some(5));
    assert!(missing.stdout.is_empty());

    let svc_log = devcroft::services::log_path(&h.project, "flog-sbx");
    std::fs::create_dir_all(svc_log.parent().unwrap()).unwrap();
    std::fs::write(&svc_log, b"db | initial\napi | ignored-initial\n").unwrap();

    let child = h
        .cmd(&["logs", "flog-sbx", "--service", "db", "-f"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    std::thread::sleep(Duration::from_millis(150));

    // 1. Partial line split across two writes + unrelated service line + invalid UTF-8 bytes.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&svc_log)
            .unwrap();
        f.write_all(b"db | part1").unwrap();
        f.flush().unwrap();
    }
    std::thread::sleep(Duration::from_millis(120));
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&svc_log)
            .unwrap();
        f.write_all(b" part2\napi | mentions db in body\ndb | raw \xff\xfe bytes\n")
            .unwrap();
        f.flush().unwrap();
    }
    std::thread::sleep(Duration::from_millis(150));

    // 2. Truncate in place on the same inode.
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&svc_log)
            .unwrap();
        f.write_all(b"db | after-truncate\n").unwrap();
        f.flush().unwrap();
    }
    std::thread::sleep(Duration::from_millis(150));

    // 3. Recreate at a new inode via rename.
    let tmp_log = svc_log.with_extension("log.new");
    std::fs::write(&tmp_log, b"db | after-recreate\n").unwrap();
    std::fs::rename(&tmp_log, &svc_log).unwrap();
    std::thread::sleep(Duration::from_millis(150));

    // 4. Remove the followed source -> follower exits cleanly with code 0.
    std::fs::remove_file(&svc_log).unwrap();

    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));

    let stdout_bytes = out.stdout;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("log truncated"), "stderr:\n{stderr}");
    assert!(stderr.contains("log recreated"), "stderr:\n{stderr}");
    assert!(stderr.contains("log source removed"), "stderr:\n{stderr}");

    // Verify exact raw lines emitted on piped stdout (including invalid UTF-8 bytes,
    // complete partial line assembly, truncate, recreate, and zero false-positive `api` lines).
    let lines: Vec<&[u8]> = stdout_bytes
        .strip_suffix(b"\n")
        .unwrap_or(&stdout_bytes)
        .split(|&b| b == b'\n')
        .collect();
    assert_eq!(
        lines,
        vec![
            &b"db | initial"[..],
            &b"db | part1 part2"[..],
            &b"db | raw \xff\xfe bytes"[..],
            &b"db | after-truncate"[..],
            &b"db | after-recreate"[..],
        ],
        "unexpected followed lines: {:?}",
        lines
            .iter()
            .map(|l| String::from_utf8_lossy(l))
            .collect::<Vec<_>>()
    );
}
