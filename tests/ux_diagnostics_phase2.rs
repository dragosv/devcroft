//! Integration tests for `add-ux-diagnostics-phase2`:
//! - D1: `ssh-config --diff` (pure preview, zero key generation, byte-for-byte
//!   parity with `--write`, refusal on unreadable/ambiguous `~/.ssh/config`)
//! - D2: `status --next` (text + `--json --next`, target-valid commands,
//!   preflight `--plan` before `--recreate`, failed service, missing manifest)
//! - D3: `why --env <NAME> --recorded` (origins without values) and
//!   `why --exec <CMD>` (calculated provenance + caveat)
//! - D4: `policy --diff` (labeled recorded vs desired runtime diff, `up`-only
//!   grant separation, provisioning separation, unrecorded refusal).
//!
//! Runs with no external provider and no kernel sandbox dependency, so it never
//! self-skips.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devcroft::config::BrokerDecl;
use devcroft::keeper::protocol::{self, Frame, QueryResult};
use devcroft::lifecycle::{Allocation, KEEPER_PROTOCOL_VERSION, Meta, StatePaths, policy_digest};
use devcroft::policy::{self, Origin};
use devcroft::runtime::provenance::{Entry, Provenance, Record as ProvenanceRecord};
use devcroft::services::PolicyArtifact;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Harness {
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl Harness {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from("/tmp").join(format!("du2-{tag}-{}-{id}", std::process::id()));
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

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.project, args, &[])
    }

    fn run_in(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_devcroft"));
        cmd.current_dir(cwd)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"));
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

fn sample_meta(project_root: &Path, provider: Option<&str>) -> Meta {
    let mut value = serde_json::json!({
        "project_root": project_root.to_string_lossy(),
        "env_fingerprint": "fp-1",
        "resolved_backend": "process",
        "keeper_protocol_version": KEEPER_PROTOCOL_VERSION,
    });
    if let Some(p) = provider {
        value["provider"] = serde_json::json!(p);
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

fn write_live_pidfile(pidfile: &Path) {
    let pid = std::process::id();
    let start_time = current_process_start_time(pid).unwrap();
    std::fs::write(pidfile, format!("{pid} {start_time}\n")).unwrap();
}

// =========================================================================
// D1: ssh-config --diff and strict validation
// =========================================================================

#[test]
fn ssh_config_diff_is_pure_generates_no_keys_and_matches_write() {
    let h = Harness::new("sshd");
    let ssh_dir = h.home.join(".ssh");
    let ssh_cfg = ssh_dir.join("config");
    let key_priv = h.home.join(".local/share/devcroft/id_ed25519");
    let key_pub = h.home.join(".local/share/devcroft/id_ed25519.pub");

    let diff = h.run(&["ssh-config", "--diff"]);
    assert_eq!(diff.status.code(), Some(0));
    let stdout = String::from_utf8(diff.stdout).unwrap();
    let stderr = String::from_utf8(diff.stderr).unwrap();
    assert!(stdout.contains("--- /dev/null"), "stdout:\n{stdout}");
    assert!(stdout.contains("+Host *.devcroft"), "stdout:\n{stdout}");
    assert!(
        stderr.contains("preview only"),
        "expected keypair preview note on stderr:\n{stderr}"
    );
    assert!(!ssh_cfg.exists(), "--diff must not create ~/.ssh/config");
    assert!(!ssh_dir.exists(), "--diff must not create ~/.ssh");
    assert!(!key_priv.exists(), "--diff must not generate private key");
    assert!(!key_pub.exists(), "--diff must not generate public key");

    let expected_plan =
        devcroft::ssh::plan_ssh_config(&ssh_cfg, &key_priv.to_string_lossy()).unwrap();

    let written = h.run(&["ssh-config", "--write"]);
    assert_eq!(
        written.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&ssh_cfg).unwrap(),
        expected_plan.after
    );
    assert!(key_priv.exists());
    assert!(key_pub.exists());

    // Second diff reports no changes.
    let diff2 = h.run(&["ssh-config", "--diff"]);
    assert_eq!(diff2.status.code(), Some(0));
    assert!(
        String::from_utf8(diff2.stdout)
            .unwrap()
            .contains("no changes")
    );
}

#[test]
fn ssh_config_refuses_ambiguous_and_unreadable_configs_without_writing_or_generating_keys() {
    let h = Harness::new("ssherr");
    let ssh_dir = h.home.join(".ssh");
    let ssh_cfg = ssh_dir.join("config");
    let key_priv = h.home.join(".local/share/devcroft/id_ed25519");
    std::fs::create_dir_all(&ssh_dir).unwrap();

    // 1. Ambiguous: unmatched BEGIN_MARKER without END_MARKER.
    let malformed =
        "Host keep-me\n# >>> devcroft managed block — do not edit >>>\nHost *.devcroft\n";
    std::fs::write(&ssh_cfg, malformed).unwrap();

    for flag in ["--diff", "--write"] {
        let out = h.run(&["ssh-config", flag]);
        assert_eq!(out.status.code(), Some(2), "flag {flag}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("config:"), "stderr:\n{stderr}");
        assert!(stderr.contains("ambiguous"), "stderr:\n{stderr}");
        assert_eq!(std::fs::read_to_string(&ssh_cfg).unwrap(), malformed);
        assert!(
            !key_priv.exists(),
            "{flag} must not generate keys on refusal"
        );
    }

    // 2. Unreadable: ~/.ssh/config is a directory instead of a file (never
    // treated as empty!).
    std::fs::remove_file(&ssh_cfg).unwrap();
    std::fs::create_dir(&ssh_cfg).unwrap();
    for flag in ["--diff", "--write"] {
        let out = h.run(&["ssh-config", flag]);
        assert_eq!(out.status.code(), Some(1), "flag {flag}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            stderr.contains("refusing to treat it as empty"),
            "stderr:\n{stderr}"
        );
        assert!(ssh_cfg.is_dir());
        assert!(!key_priv.exists());
    }
}

// =========================================================================
// D2: status --next
// =========================================================================

#[test]
fn status_next_recommends_plan_before_recreate_and_logs_for_failed_service() {
    let h = Harness::new("next1");
    h.write_manifest("[sandbox]\nname = \"nxt-sbx\"\n[env]\nprovider = \"flox\"\n");

    let mut meta = sample_meta(&h.project, Some("nix"));
    meta.declared_services = vec!["db".to_string()];
    meta.manifest_sha256 = Some("0000000000000000".to_string());
    meta.trust_state = Some(devcroft::trust::TrustState::Trusted);
    let paths = write_meta_for(&h, "nxt-sbx", &meta);

    let listener = UnixListener::bind(&paths.socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    write_live_pidfile(&paths.pidfile);

    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut answered = 0;
        while Instant::now() < deadline && answered < 2 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    if let Ok(Frame::Query) = protocol::read_frame(&mut stream) {
                        let _ = protocol::write_frame(
                            &mut stream,
                            &Frame::QueryResult(QueryResult {
                                uptime_secs: 50,
                                sessions: vec![],
                            }),
                        );
                        answered += 1;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // JSON with --next includes `next_steps` in one valid JSON document.
    let json_next = h.run(&["status", "--json", "--next"]);
    assert_eq!(json_next.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&json_next.stdout).unwrap();
    let steps = v["next_steps"].as_array().expect("next_steps array");
    let cmds: Vec<&str> = steps
        .iter()
        .map(|s| s["command"].as_str().unwrap())
        .collect();

    assert!(
        cmds.contains(&"devcroft logs nxt-sbx --service db"),
        "expected service log step, got: {cmds:?}"
    );
    assert!(
        cmds.contains(&"devcroft policy --diff nxt-sbx"),
        "expected policy --diff step, got: {cmds:?}"
    );
    let plan_idx = cmds
        .iter()
        .position(|c| *c == "devcroft up --plan nxt-sbx --recreate")
        .expect("must recommend `up --plan ... --recreate`");
    let rec_idx = cmds
        .iter()
        .position(|c| *c == "devcroft up nxt-sbx --recreate")
        .expect("must include `up ... --recreate`");
    assert!(plan_idx < rec_idx, "plan must precede recreate: {cmds:?}");
    assert_eq!(steps[plan_idx]["safety"], "read_only");
    assert_eq!(steps[rec_idx]["safety"], "destructive_validate_first");

    // Plain `status --json` without `--next` omits `next_steps`.
    let plain_json = h.run(&["status", "--json"]);
    assert_eq!(plain_json.status.code(), Some(0));
    let v2: serde_json::Value = serde_json::from_slice(&plain_json.stdout).unwrap();
    assert!(v2.get("next_steps").is_none());

    server.join().unwrap();
}

#[test]
fn status_next_never_recommends_up_when_manifest_is_missing() {
    let h = Harness::new("nextmiss");
    let gone = h.root.join("gone-checkout");
    let meta = sample_meta(&gone, Some("nix"));
    let _paths = write_meta_for(&h, "gone-sbx", &meta);

    let out = h.run_in(&h.home, &["status", "gone-sbx", "--json", "--next"], &[]);
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["desired"]["state"], "missing");
    let steps = v["next_steps"].as_array().unwrap();
    for s in steps {
        let cmd = s["command"].as_str().unwrap();
        assert!(
            !cmd.starts_with("devcroft up"),
            "must not recommend `up` when manifest is missing: {cmd}"
        );
    }
}

// =========================================================================
// D3: why --env --recorded and why --exec
// =========================================================================

#[test]
fn why_env_recorded_reports_origins_and_never_prints_values() {
    let h = Harness::new("whyenv");
    h.write_manifest("[sandbox]\nname = \"env-sbx\"\n[env]\nprovider = \"nix\"\n");

    // No recorded generation yet => UNKNOWN, exit 1.
    let no_meta = h.run(&["why", "--env", "SECRET_KEY", "--recorded"]);
    assert_eq!(no_meta.status.code(), Some(1));
    assert!(
        String::from_utf8(no_meta.stdout)
            .unwrap()
            .contains("UNKNOWN")
    );

    let mut meta = sample_meta(&h.project, Some("nix"));
    meta.credentials = vec!["SECRET_KEY".to_string()];
    meta.brokers = vec![BrokerDecl {
        host: "api.anthropic.com".to_string(),
        header: "x-api-key".to_string(),
        env: "ANTHROPIC_API_KEY".to_string(),
        endpoint_env: "ANTHROPIC_BASE_URL".to_string(),
        placeholder: None,
    }];
    meta.allocations = vec![Allocation {
        service: "postgres".to_string(),
        var: "PGPORT".to_string(),
        port: 15432,
    }];
    let _paths = write_meta_for(&h, "env-sbx", &meta);

    let cred = h.run_in(
        &h.project,
        &["why", "--env", "SECRET_KEY", "--recorded"],
        &[("SECRET_KEY", "SUPER-SECRET-VALUE-123")],
    );
    assert_eq!(cred.status.code(), Some(0));
    let out = String::from_utf8(cred.stdout).unwrap();
    assert!(out.contains("PRESENT (recorded)"), "{out}");
    assert!(out.contains("[credentials] env"), "{out}");
    assert!(!out.contains("SUPER-SECRET-VALUE-123"));

    let broker = h.run_in(
        &h.project,
        &["why", "--env", "ANTHROPIC_API_KEY", "--recorded"],
        &[("ANTHROPIC_API_KEY", "SK-SECRET-VALUE")],
    );
    assert_eq!(broker.status.code(), Some(0));
    let out = String::from_utf8(broker.stdout).unwrap();
    assert!(out.contains("[[credentials.broker]]"), "{out}");
    assert!(out.contains("api.anthropic.com"), "{out}");
    assert!(!out.contains("SK-SECRET-VALUE"));

    let port = h.run(&["why", "--env", "PGPORT", "--recorded"]);
    assert_eq!(port.status.code(), Some(0));
    let out = String::from_utf8(port.stdout).unwrap();
    assert!(out.contains("network.services.postgres"), "{out}");
    assert!(!out.contains("15432"), "must not print port value");
}

#[test]
fn why_exec_reports_recorded_provenance_and_caveat() {
    let h = Harness::new("whyexec");
    h.write_manifest("[sandbox]\nname = \"exec-sbx\"\n[env]\nprovider = \"nix\"\n");

    let mut meta = sample_meta(&h.project, Some("nix"));
    meta.base_runtime = Some(ProvenanceRecord {
        revision: 1,
        native: None,
        entries: vec![
            Entry {
                name: "sh".to_string(),
                lookup: devcroft::runtime::provenance::BY_NAME.to_string(),
                provenance: Provenance::Runtime {
                    generation: 5,
                    path: "/opt/runtime/bin/sh".to_string(),
                },
            },
            Entry {
                name: "sh".to_string(),
                lookup: "/bin/sh".to_string(),
                provenance: Provenance::Runtime {
                    generation: 5,
                    path: "/opt/runtime/bin/sh".to_string(),
                },
            },
        ],
    });
    let _paths = write_meta_for(&h, "exec-sbx", &meta);

    let known = h.run(&["why", "--exec", "sh"]);
    assert_eq!(known.status.code(), Some(0));
    let out = String::from_utf8(known.stdout).unwrap();
    assert!(out.contains("RESOLVED"), "{out}");
    assert!(out.contains("runtime:gen-5:/opt/runtime/bin/sh"), "{out}");
    assert!(out.contains("cwd, per-session PATH"), "{out}");

    let unknown = h.run(&["why", "--exec", "my-custom-tool"]);
    assert_eq!(unknown.status.code(), Some(0));
    let out = String::from_utf8(unknown.stdout).unwrap();
    assert!(out.contains("UNKNOWN"), "{out}");
    assert!(out.contains("cwd, per-session PATH"), "{out}");

    let denied_path = h.home.join(".ssh/id_rsa");
    let denied = h.run(&["why", "--exec", &denied_path.to_string_lossy()]);
    assert_eq!(denied.status.code(), Some(0));
    let out = String::from_utf8(denied.stdout).unwrap();
    assert!(out.contains("DENIED"), "{out}");
    assert!(out.contains("cwd, per-session PATH"), "{out}");
}

// =========================================================================
// D4: policy --diff
// =========================================================================

#[test]
fn policy_diff_labels_views_separates_up_grants_and_provisioning_and_refuses_unrecorded() {
    let h = Harness::new("poldiff");
    let old_toml = "\
[sandbox]
name = \"diff-sbx\"
[env]
provider = \"nix\"
[network]
default = \"deny\"
allow = [\"api.old.com\"]
[provisioning.network]
allow = [\"cache.old.com\"]
";
    h.write_manifest(old_toml);
    h.trust_manifest();

    // Unrecorded sandbox => refused with exit 2.
    let unrec = h.run(&["policy", "--diff"]);
    assert_eq!(unrec.status.code(), Some(2));
    assert!(
        String::from_utf8(unrec.stderr)
            .unwrap()
            .contains("no recorded generation")
    );

    // Record a verified policy artifact including an `up`-only `provider:nix` grant.
    let (old_manifest, _) = devcroft::config::parse(old_toml).unwrap();
    let mut recorded_policy = policy::compile(&old_manifest);
    recorded_policy.provisioning_network_allow = old_manifest.provisioning.network.allow.clone();
    recorded_policy
        .filesystem_read
        .push(policy::AnnotatedValue {
            value: "/nix/store/fake-closure".to_string(),
            origin: Origin::Provider("nix"),
        });
    let artifact = PolicyArtifact::new(recorded_policy).with_provider("nix");
    let artifact_bytes = serde_json::to_vec_pretty(&artifact).unwrap();
    let artifact_path = devcroft::services::policy_artifact(&h.project, "diff-sbx");
    std::fs::create_dir_all(artifact_path.parent().unwrap()).unwrap();
    std::fs::write(&artifact_path, &artifact_bytes).unwrap();

    let mut meta = sample_meta(&h.project, Some("nix"));
    meta.policy_digest = Some(policy_digest(&artifact_bytes));
    let _paths = write_meta_for(&h, "diff-sbx", &meta);

    // Edit manifest and trust it so desired reflects the new network/provisioning allowlists.
    let new_toml = "\
[sandbox]
name = \"diff-sbx\"
[env]
provider = \"nix\"
[network]
default = \"deny\"
allow = [\"api.new.com\"]
[provisioning.network]
allow = [\"cache.new.com\"]
";
    h.write_manifest(new_toml);
    h.trust_manifest();

    let diff = h.run(&["policy", "--diff"]);
    assert_eq!(
        diff.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let out = String::from_utf8(diff.stdout).unwrap();
    assert!(
        out.contains("--- recorded (generation runtime policy)"),
        "{out}"
    );
    assert!(
        out.contains("+++ desired (current manifest runtime policy after read-only admission)"),
        "{out}"
    );
    assert!(
        out.contains("- network.allow_domain: api.old.com (manifest:network.allow)"),
        "{out}"
    );
    assert!(
        out.contains("+ network.allow_domain: api.new.com (manifest:network.allow)"),
        "{out}"
    );
    // `provider:nix` grant must appear in `recorded_only_up_grants`, NEVER as a `-` removal!
    assert!(
        !out.contains("- filesystem.read: /nix/store/fake-closure"),
        "up-only provider grant must not look like a manifest removal:\n{out}"
    );
    assert!(
        out.contains("recorded_only_up_grants"),
        "missing up-only section:\n{out}"
    );
    assert!(
        out.contains("filesystem.read: /nix/store/fake-closure (provider:nix)"),
        "missing provider grant in up-only section:\n{out}"
    );
    // Provisioning diff stays in its own labeled section.
    let prov_idx = out
        .find("provisioning (separate from runtime; [provisioning.network] allow):")
        .expect("missing provisioning section");
    let prov_section = &out[prov_idx..];
    assert!(prov_section.contains("- cache.old.com"), "{prov_section}");
    assert!(prov_section.contains("+ cache.new.com"), "{prov_section}");
}
