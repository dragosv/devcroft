//! Integration tests for `add-ux-diagnostics`:
//! - D1: `up` SSH tunnel hint (`ssh -L ... -N <name>.devcroft`, never `devcroft ssh -L`)
//! - D2: bounded log reading and `logs --service <svc>` verified attribution
//! - D3: `init --print` pure preview (zero writes, byte-for-byte parity)
//! - D4: `up --plan` static read-only planner (all actions, zero side effects)
//! - D5: `status --json` v1 DTO (shared view, no `proxy_token`, legacy `Meta`,
//!   moved/invalid manifest, unreadable `Meta`, unreachable supervisor,
//!   and wedged keeper timeout).
//!
//! Runs with no external provider and no kernel sandbox dependency, so it never
//! self-skips.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devcroft::keeper::protocol::{self, Frame, QueryResult};
use devcroft::lifecycle::{KEEPER_PROTOCOL_VERSION, MAX_LOG_READ_BYTES, Meta, StatePaths};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Harness {
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl Harness {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        // Short path under /tmp so Unix sockets stay well below macOS's 104-byte SUN_LEN.
        let root = PathBuf::from("/tmp").join(format!("du-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("h");
        let project = root.join("p");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        // Canonicalize so macOS `/tmp` -> `/private/tmp` matches `discover`'s
        // canonical project root in `meta.project_root`.
        let root = root.canonicalize().unwrap();
        let home = home.canonicalize().unwrap();
        let project = project.canonicalize().unwrap();
        Self {
            root,
            home,
            project,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.project, args, &[])
    }

    fn run_in(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_devcroft"));
        cmd.current_dir(cwd)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env_remove("DEVCROFT_SECRET_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn state_dir(&self, sandbox: &str) -> PathBuf {
        self.home.join(".local/share/devcroft").join(sandbox)
    }

    fn write_manifest(&self, content: &str) {
        std::fs::write(self.project.join("devcroft.toml"), content).unwrap();
    }

    fn trust_manifest(&self) {
        let loaded = devcroft::config::load_verified_at(&self.project).unwrap();
        let out = self.run(&["trust", "--yes", "--sha256", &loaded.sha256]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "trust failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn sample_meta(project_root: &Path, provider: Option<&str>, proxy_token: Option<&str>) -> Meta {
    let mut value = serde_json::json!({
        "project_root": project_root.to_string_lossy(),
        "env_fingerprint": "fp-1",
        "resolved_backend": "process",
        "keeper_protocol_version": KEEPER_PROTOCOL_VERSION,
    });
    if let Some(p) = provider {
        value["provider"] = serde_json::json!(p);
    }
    if let Some(tok) = proxy_token {
        value["proxy_token"] = serde_json::json!(tok);
    }
    serde_json::from_value(value).unwrap()
}

fn write_meta_for(h: &Harness, sandbox: &str, meta: &Meta) -> StatePaths {
    let dir = h.state_dir(sandbox);
    std::fs::create_dir_all(&dir).unwrap();
    let paths = StatePaths::in_dir(dir);
    std::fs::write(&paths.meta, serde_json::to_vec_pretty(meta).unwrap()).unwrap();
    paths
}

fn write_live_pidfile(pidfile: &Path) {
    // Capture current process's own pid and start time via `write_pidfile`?
    // `write_pidfile` is private; writing `<pid> 0` would mismatch start_time.
    // Instead, call a quick helper? Wait — we can check if `health` matches
    // by spawning nothing? No: let's inspect the current process start time or
    // test wedged keeper via the library seam? Wait: on macOS & Linux we can
    // write the real start_time using the same OS call, OR let's spawn a tiny
    // mock keeper thread in-process! Let's compute start_time for `std::process::id()`.
    let pid = std::process::id();
    let start_time = current_process_start_time(pid).expect("current pid must have start time");
    std::fs::write(pidfile, format!("{pid} {start_time}\n")).unwrap();
}

#[cfg(not(target_os = "linux"))]
fn current_process_start_time(_pid: u32) -> Option<u64> {
    // Matches `lifecycle::state::process_start_time` on non-Linux hosts.
    Some(0)
}

#[cfg(target_os = "linux")]
fn current_process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    fields.get(19)?.parse::<u64>().ok()
}

// =========================================================================
// D3: init --print
// =========================================================================

#[test]
fn init_print_writes_nothing_and_matches_real_init_byte_for_byte() {
    let h = Harness::new("initp");
    std::fs::create_dir_all(h.project.join(".flox")).unwrap();
    // Make it a git dir so real `init` would touch `.gitignore`, verifying
    // `--print` does NOT touch `.gitignore`.
    std::fs::create_dir_all(h.project.join(".git")).unwrap();

    let preview = h.run(&["init", "--print"]);
    assert_eq!(preview.status.code(), Some(0));
    let preview_stdout = String::from_utf8(preview.stdout).unwrap();
    let preview_stderr = String::from_utf8(preview.stderr).unwrap();

    assert!(preview_stdout.contains("provider = \"flox\""));
    assert!(preview_stderr.contains("untrusted until you run `devcroft trust`"));
    assert!(!h.project.join("devcroft.toml").exists());
    assert!(!h.project.join(".gitignore").exists());
    assert!(!h.project.join(".claude").exists());

    let real = h.run(&["init"]);
    assert_eq!(real.status.code(), Some(0));
    let written = std::fs::read_to_string(h.project.join("devcroft.toml")).unwrap();
    assert_eq!(preview_stdout, written);

    // Previewing again when devcroft.toml already exists succeeds and leaves
    // the file untouched.
    let sentinel = "# user customized\n[sandbox]\nname = \"custom\"\n[env]\nprovider = \"nix\"\n";
    std::fs::write(h.project.join("devcroft.toml"), sentinel).unwrap();
    let preview_existing = h.run(&["init", "--print"]);
    assert_eq!(preview_existing.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(h.project.join("devcroft.toml")).unwrap(),
        sentinel
    );
}

#[test]
fn init_print_with_agent_validates_without_writing() {
    let h = Harness::new("initpa");
    let ok = h.run(&["init", "--print", "--agent", "claude-code"]);
    assert_eq!(ok.status.code(), Some(0));
    assert!(!h.project.join("devcroft.toml").exists());
    assert!(!h.project.join(".claude").exists());

    // Invalid .claude/settings.json fails with exit 2 and writes nothing.
    std::fs::create_dir_all(h.project.join(".claude")).unwrap();
    std::fs::write(h.project.join(".claude/settings.json"), "{not-json").unwrap();
    let bad = h.run(&["init", "--print", "--agent", "claude-code"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(!h.project.join("devcroft.toml").exists());
    assert!(!h.project.join(".claude/hooks").exists());
}

// =========================================================================
// D1 & D4: up --plan and SSH tunnel hint
// =========================================================================

#[test]
fn up_plan_on_new_checkout_is_read_only_and_classifies_actions() {
    let h = Harness::new("plan1");
    h.write_manifest("[sandbox]\nname = \"plan-demo\"\n[env]\nprovider = \"nix\"\n");

    // Untrusted checkout with evaluator provider => refuse (exit 2), zero writes.
    let untrusted = h.run(&["up", "--plan"]);
    assert_eq!(untrusted.status.code(), Some(2));
    let out = String::from_utf8(untrusted.stdout).unwrap();
    assert!(out.contains("action: refuse"), "stdout:\n{out}");
    assert!(out.contains("untrusted checkout"), "stdout:\n{out}");
    assert!(out.contains("declared:"), "stdout:\n{out}");
    assert!(out.contains("recorded:\n  state: none"), "stdout:\n{out}");
    assert!(out.contains("unknown_until_resolution:"), "stdout:\n{out}");
    assert!(!h.state_dir("plan-demo").exists());
    assert!(
        !h.home.join(".local/share/devcroft/plan-demo.lock").exists(),
        "up --plan must not create a lifecycle lock file"
    );
    assert!(!h.project.join(".devcroft").exists());

    // Trust the manifest => action: create (exit 0), still zero state writes.
    h.trust_manifest();
    let create = h.run(&["up", "--plan"]);
    let out = String::from_utf8(create.stdout).unwrap();
    let err = String::from_utf8(create.stderr).unwrap();
    assert_eq!(
        create.status.code(),
        Some(0),
        "stdout:\n{out}\nstderr:\n{err}"
    );
    assert!(out.contains("action: create"), "stdout:\n{out}");
    assert!(!h.state_dir("plan-demo").exists());
    assert!(!h.home.join(".local/share/devcroft/plan-demo.lock").exists());

    // Record Meta without a running keeper => start_existing (exit 0).
    let meta = sample_meta(&h.project, Some("nix"), Some("SECRET-SHOULD-NOT-LEAK"));
    let paths = write_meta_for(&h, "plan-demo", &meta);
    let start_existing = h.run(&["up", "--plan"]);
    assert_eq!(start_existing.status.code(), Some(0));
    let out = String::from_utf8(start_existing.stdout).unwrap();
    assert!(out.contains("action: start_existing"), "stdout:\n{out}");
    assert!(!out.contains("SECRET-SHOULD-NOT-LEAK"));

    // Dead pidfile => recover_stale (exit 0).
    std::fs::write(&paths.pidfile, "999999 1\n").unwrap();
    let stale = h.run(&["up", "--plan"]);
    assert_eq!(stale.status.code(), Some(0));
    let out = String::from_utf8(stale.stdout).unwrap();
    assert!(out.contains("action: recover_stale"), "stdout:\n{out}");

    // Live pidfile + listening socket => reuse_healthy without --recreate,
    // and recreate with --recreate (without requiring --yes!).
    let _listener = UnixListener::bind(&paths.socket).unwrap();
    write_live_pidfile(&paths.pidfile);
    let reuse = h.run(&["up", "--plan"]);
    assert_eq!(reuse.status.code(), Some(0));
    let out = String::from_utf8(reuse.stdout).unwrap();
    assert!(out.contains("action: reuse_healthy"), "stdout:\n{out}");

    let recreate = h.run(&["up", "--plan", "--recreate"]);
    assert_eq!(recreate.status.code(), Some(0));
    let out = String::from_utf8(recreate.stdout).unwrap();
    assert!(out.contains("action: recreate"), "stdout:\n{out}");
    assert!(
        out.contains("--yes"),
        "should note non-interactive --yes:\n{out}"
    );
}

#[test]
fn up_plan_expose_refusal_uses_valid_openssh_tunnel_hint() {
    let h = Harness::new("hint");
    h.write_manifest(
        "[sandbox]\nname = \"hint-sbx\"\n[env]\nprovider = \"nix\"\n\
         [network.services.db]\nvar = \"PGPORT\"\nport = 5432\nexpose = true\n",
    );
    h.trust_manifest();

    let out = h.run(&["up", "--plan"]);
    assert_eq!(out.status.code(), Some(2));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("action: refuse"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("ssh -L <local>:127.0.0.1:<port> -N hint-sbx.devcroft"),
        "expected valid OpenSSH tunnel hint:\n{stdout}"
    );
    assert!(
        !stdout.contains("devcroft ssh -L"),
        "must never suggest `devcroft ssh -L`:\n{stdout}"
    );
}

#[test]
fn up_plan_does_not_execute_credential_commands_or_mutate_trust_records() {
    let h = Harness::new("plancmd");
    h.write_manifest(
        "[sandbox]\nname = \"cmd-sbx\"\n[env]\nprovider = \"nix\"\n\
         [network]\ndefault = \"deny\"\nallow = [\"api.anthropic.com\"]\n",
    );
    h.trust_manifest();

    // Edit manifest AFTER trusting; `up --plan` must NOT invalidate the stored
    // approval record on disk (admit_read_only).
    let trust_dir = h.home.join(".local/share/devcroft/trust");
    let before_entries: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&trust_dir)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            let b = std::fs::read(&p).unwrap();
            (p, b)
        })
        .collect();

    h.write_manifest(
        "[sandbox]\nname = \"cmd-sbx\"\n[env]\nprovider = \"nix\"\n\
         [network]\ndefault = \"deny\"\nallow = [\"api.anthropic.com\", \"example.org\"]\n",
    );

    // Configure an agent with a credential command that writes a sentinel file
    // if executed.
    let marker = h.root.join("cred-cmd-ran");
    std::fs::create_dir_all(h.home.join(".config/devcroft")).unwrap();
    std::fs::write(
        h.home.join(".config/devcroft/config.toml"),
        format!(
            "[agent]\nname = \"claude-code\"\n\
             [agent.credentials.claude-code]\n\
             command = [\"/bin/sh\", \"-c\", \"touch {}\"]\n",
            marker.display()
        ),
    )
    .unwrap();

    let out = h.run(&["up", "--plan"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        !marker.exists(),
        "up --plan must never execute credential commands"
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("would be invalidated on up"),
        "expected read-only invalidation note:\n{stdout}"
    );
    assert!(
        stdout.contains("unverified (candidate agent broker"),
        "candidate agent broker must be labeled unverified:\n{stdout}"
    );

    // Confirm trust record bytes on disk did NOT change.
    for (p, old_bytes) in before_entries {
        assert_eq!(
            std::fs::read(&p).unwrap(),
            old_bytes,
            "up --plan mutated trust record {}",
            p.display()
        );
    }
}

// =========================================================================
// D2: logs --service and bounded reads
// =========================================================================

#[test]
fn logs_service_verifies_attribution_and_rejects_unknown_services() {
    let h = Harness::new("logs");
    let mut meta = sample_meta(&h.project, Some("nix"), None);
    meta.declared_services = vec!["api".to_string(), "postgres".to_string()];
    let paths = write_meta_for(&h, "log-sbx", &meta);
    std::fs::write(&paths.log, "keeper: started\n").unwrap();

    // Unknown service => exit 2, layer config.
    let bad = h.run(&["logs", "log-sbx", "--service", "redis"]);
    assert_eq!(bad.status.code(), Some(2));
    let stderr = String::from_utf8(bad.stderr).unwrap();
    assert!(stderr.contains("config:"), "stderr:\n{stderr}");
    assert!(stderr.contains("api, postgres"), "stderr:\n{stderr}");

    // Missing services.log => exit 5, layer keeper (does NOT dump keeper log).
    let missing = h.run(&["logs", "log-sbx", "--service", "postgres"]);
    assert_eq!(missing.status.code(), Some(5));
    assert!(missing.stdout.is_empty());
    let stderr = String::from_utf8(missing.stderr).unwrap();
    assert!(stderr.contains("keeper:"), "stderr:\n{stderr}");

    // Populate services.log with real attributions and false-positive mentions.
    let svc_log = devcroft::services::log_path(&h.project, "log-sbx");
    std::fs::create_dir_all(svc_log.parent().unwrap()).unwrap();
    std::fs::write(
        &svc_log,
        concat!(
            "postgres   | booting database\n",
            "api        | connecting to postgres failed\n",
            "2026-09-01 12:00:00 postgres | listening on 5432\n",
            "api        | [postgres] mentioned inside body\n",
            "\x1b[32mpostgres\x1b[0m | ready for queries\n",
            "26-09-01 12:00:01.100 INF msg=\"process=postgres\" process=api\n",
            "26-09-01 12:00:02.200 INF probe passed process=postgres\n",
            "[postgres] checkpoint complete\n",
            "unattributed supervisor line about postgres\n",
        ),
    )
    .unwrap();

    let out = h.run(&["logs", "log-sbx", "--service", "postgres"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 5, "unexpected filtered lines:\n{stdout}");
    assert!(lines[0].contains("booting database"));
    assert!(lines[1].contains("listening on 5432"));
    assert!(lines[2].contains("\x1b[32mpostgres\x1b[0m | ready for queries"));
    assert!(lines[3].contains("probe passed process=postgres"));
    assert!(lines[4].contains("[postgres] checkpoint complete"));

    // `--tail 2` returns only the last 2 attributed lines.
    let tail = h.run(&["logs", "log-sbx", "--service", "postgres", "--tail", "2"]);
    assert_eq!(tail.status.code(), Some(0));
    let tail_stdout = String::from_utf8(tail.stdout).unwrap();
    let tail_lines: Vec<&str> = tail_stdout.lines().collect();
    assert_eq!(tail_lines.len(), 2, "tail stdout:\n{tail_stdout}");
    assert!(tail_lines[0].contains("probe passed process=postgres"));
    assert!(tail_lines[1].contains("[postgres] checkpoint complete"));
}

#[test]
fn logs_bounds_memory_on_oversized_files_on_line_boundaries() {
    let h = Harness::new("biglog");
    let meta = sample_meta(&h.project, Some("nix"), None);
    let paths = write_meta_for(&h, "big-sbx", &meta);

    // Write slightly over MAX_LOG_READ_BYTES (4 MiB).
    let line = b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n"; // 64 bytes
    let count = (MAX_LOG_READ_BYTES / line.len()) + 200;
    let mut buf = Vec::with_capacity(count * line.len() + 32);
    for _ in 0..count {
        buf.extend_from_slice(line);
    }
    buf.extend_from_slice(b"FINAL-LINE-MARKER\n");
    std::fs::write(&paths.log, &buf).unwrap();

    let out = h.run(&["logs", "big-sbx"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.len() <= MAX_LOG_READ_BYTES);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(
        stdout.starts_with("0123456789abcdef"),
        "must align on line boundary"
    );
    assert!(stdout.ends_with("FINAL-LINE-MARKER\n"));
    assert!(
        stderr.contains("snapshot cap"),
        "expected truncation note on stderr:\n{stderr}"
    );
}

// =========================================================================
// D5: status --json v1 DTO
// =========================================================================

#[test]
fn status_json_emits_single_v1_dto_excludes_proxy_token_and_preserves_legacy_provider_null() {
    let h = Harness::new("stjson");
    h.write_manifest("[sandbox]\nname = \"st-sbx\"\n[env]\nprovider = \"flox\"\n");

    // Legacy Meta: no `provider` field, WITH a `proxy_token` and declared
    // service whose supervisor socket does not exist.
    let mut meta = sample_meta(&h.project, None, Some("SUPER-SECRET-PROXY-TOKEN"));
    meta.declared_services = vec!["db".to_string()];
    let _paths = write_meta_for(&h, "st-sbx", &meta);

    let out = h.run(&["status", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).unwrap();

    assert!(!stdout.contains("SUPER-SECRET-PROXY-TOKEN"));
    assert!(!stdout.contains("proxy_token"));

    // Must parse as a single JSON document.
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("single valid JSON doc");
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["sandbox"], "st-sbx");
    assert_eq!(v["desired"]["state"], "present");
    assert_eq!(v["desired"]["provider"], "flox");
    assert_eq!(v["recorded"]["state"], "present");
    // Legacy Meta without provider must stay null (never backfilled from desired).
    assert!(v["recorded"]["provider"].is_null(), "got: {v}");
    assert_eq!(v["observed"]["keeper"]["state"], "not_running");
    assert_eq!(v["observed"]["services"]["state"], "unreachable");
    assert_eq!(v["observed"]["services"]["entries"][0]["name"], "db");
    assert_eq!(
        v["observed"]["services"]["entries"][0]["health"],
        "not_started"
    );
    assert_eq!(
        v["observed"]["services"]["entries"][0]["readiness"],
        "no_probe"
    );
}

#[test]
fn status_json_keeps_recorded_provider_distinct_when_manifest_edited() {
    let h = Harness::new("stprov");
    h.write_manifest("[sandbox]\nname = \"prov-sbx\"\n[env]\nprovider = \"flox\"\n");
    let meta = sample_meta(&h.project, Some("nix"), None);
    let _paths = write_meta_for(&h, "prov-sbx", &meta);

    let out = h.run(&["status", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["desired"]["provider"], "flox");
    assert_eq!(v["recorded"]["provider"], "nix");

    // Text view also reports the provider drift without pretending the active
    // generation switched providers.
    let text_out = h.run(&["status"]);
    assert_eq!(text_out.status.code(), Some(0));
    let text = String::from_utf8(text_out.stdout).unwrap();
    assert!(
        text.contains("provider: recorded=nix, manifest=flox"),
        "{text}"
    );
}

#[test]
fn status_by_explicit_name_works_for_moved_or_invalid_manifest_and_unreadable_meta() {
    let h = Harness::new("stmov");
    let gone_root = h.root.join("moved-away-project");
    let meta = sample_meta(&gone_root, Some("nix"), None);
    let paths = write_meta_for(&h, "moved-sbx", &meta);

    // Project root does not exist -> desired.state == "missing", exit 0.
    let moved = h.run_in(&h.home, &["status", "moved-sbx", "--json"], &[]);
    assert_eq!(
        moved.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&moved.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&moved.stdout).unwrap();
    assert_eq!(v["desired"]["state"], "missing");
    assert!(v["desired"]["degraded_capabilities"].is_null());
    assert_eq!(v["recorded"]["state"], "present");
    assert_eq!(v["recorded"]["provider"], "nix");

    // Recreate project root with invalid TOML -> desired.state == "invalid", exit 0.
    std::fs::create_dir_all(&gone_root).unwrap();
    std::fs::write(gone_root.join("devcroft.toml"), "[sandbox\nbroken toml").unwrap();
    let invalid = h.run_in(&h.home, &["status", "moved-sbx", "--json"], &[]);
    assert_eq!(invalid.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(v["desired"]["state"], "invalid");
    assert_eq!(v["recorded"]["state"], "present");

    // Corrupted meta.json -> recorded.state == "unreadable", exit 0 (concurrent recreate / damaged state).
    std::fs::write(&paths.meta, "{corrupt-json").unwrap();
    let corrupt = h.run_in(&h.home, &["status", "moved-sbx", "--json"], &[]);
    assert_eq!(corrupt.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&corrupt.stdout).unwrap();
    assert_eq!(v["recorded"]["state"], "unreadable");
    assert!(v["recorded"]["error"].is_string());
}

#[test]
fn status_json_reports_healthy_keeper_and_times_out_on_wedged_keeper() {
    // 1. Healthy keeper answering Query
    let h = Harness::new("stlive");
    h.write_manifest("[sandbox]\nname = \"live-sbx\"\n[env]\nprovider = \"nix\"\n");
    let meta = sample_meta(&h.project, Some("nix"), None);
    let paths = write_meta_for(&h, "live-sbx", &meta);
    let listener = UnixListener::bind(&paths.socket).unwrap();
    write_live_pidfile(&paths.pidfile);

    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        // First connection is `state::health`'s liveness check, second is `query_keeper`.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    if let Ok(Frame::Query) = protocol::read_frame(&mut stream) {
                        let _ = protocol::write_frame(
                            &mut stream,
                            &Frame::QueryResult(QueryResult {
                                uptime_secs: 77,
                                sessions: vec![],
                            }),
                        );
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let out = h.run(&["status", "--json"]);
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["observed"]["keeper"]["state"], "healthy");
    assert_eq!(v["observed"]["keeper"]["uptime_secs"], 77);
    assert_eq!(v["observed"]["keeper"]["session_count"], 0);

    // 2. Wedged keeper: accepts connection and holds it open without replying.
    let h2 = Harness::new("stwedg");
    h2.write_manifest("[sandbox]\nname = \"wedg-sbx\"\n[env]\nprovider = \"nix\"\n");
    let meta2 = sample_meta(&h2.project, Some("nix"), None);
    let paths2 = write_meta_for(&h2, "wedg-sbx", &meta2);
    let listener2 = UnixListener::bind(&paths2.socket).unwrap();
    write_live_pidfile(&paths2.pidfile);

    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let wedged_server = std::thread::spawn(move || {
        // Accept health probe and close, then accept Query connection and hold.
        let _probe = listener2.accept();
        let _held = listener2.accept();
        let _ = rx.recv_timeout(Duration::from_secs(10));
    });

    let started = Instant::now();
    let out2 = h2.run(&["status", "--json"]);
    let elapsed = started.elapsed();
    let _ = tx.send(());
    wedged_server.join().unwrap();

    assert_eq!(out2.status.code(), Some(0));
    assert!(
        elapsed < Duration::from_secs(6),
        "wedged keeper should time out near KEEPER_QUERY_TIMEOUT (2s), took {elapsed:?}"
    );
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(v2["observed"]["keeper"]["state"], "unknown");
    assert!(v2["observed"]["keeper"]["error"].is_string());
}
