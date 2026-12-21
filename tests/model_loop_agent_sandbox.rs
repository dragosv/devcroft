//! Real-sandbox integration tests for `model-loop-agent` (`add-agent-packages` 0.2):
//! - Scripted mode (`ProviderMode::Scripted`) with `network.allow = []`: edits a
//!   project file, runs the project test inside the sandbox, reports `passed = true`.
//! - OpenAI mode (`ProviderMode::OpenAi`) behind devcroft's broker and `fake-llm`:
//!   real key (`sk-synthetic-mla-02`) stays outside the sandbox, `fake-llm`
//!   receives it (never the placeholder) with only the 4 declared tools, and
//!   the edit + project test succeed inside the sandbox.

#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use devcroft::config::{BrokerDecl, parse};
use devcroft::lifecycle::{StatePaths, UpOptions, UpOutcome, down};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;

static ENV_LOCK: Mutex<()> = Mutex::new(());
static FIXTURE_BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

fn build_fixture_binaries() -> &'static (PathBuf, PathBuf) {
    FIXTURE_BINS.get_or_init(|| {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("Cargo.toml");
        let status = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--manifest-path",
                manifest.to_str().unwrap(),
                "--bin",
                "model-loop-agent",
                "--bin",
                "fake-llm",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "building fixture binaries failed");
        let target_debug = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("target")
            .join("debug");
        (
            target_debug.join("model-loop-agent"),
            target_debug.join("fake-llm"),
        )
    })
}

struct ReadOnlyBinRow {
    bin_dir: PathBuf,
}

impl ProviderEntry for ReadOnlyBinRow {
    fn resolve(&self, _project_root: &Path) -> Result<Resolution, ProviderError> {
        Ok(Resolution {
            env: BTreeMap::new(),
            unset: Vec::new(),
            read_only_grants: vec![self.bin_dir.to_string_lossy().into_owned()],
            activation_script: None,
            services: ServiceSupport::Unsupported,
            ran_activation_hook: false,
        })
    }

    fn fingerprint(&self, _project_root: &Path) -> Result<String, ProviderError> {
        Ok("model-loop-agent-ro-row".to_owned())
    }

    fn static_name(&self) -> &'static str {
        "nix"
    }

    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

fn prepare_project(
    tag: &str,
    mla_src: &Path,
    extra_toml: &str,
) -> (String, PathBuf, PathBuf, PathBuf) {
    let pid = std::process::id();
    let project_raw = PathBuf::from(format!("/tmp/dc-mla-{tag}-{pid}"));
    let _ = fs::remove_dir_all(&project_raw);
    fs::create_dir_all(project_raw.join("src")).unwrap();
    let project = project_raw.canonicalize().unwrap();

    fs::write(project.join("src/greeting.txt"), "hello broken\n").unwrap();
    let test_script = project.join("run_test.sh");
    fs::write(
        &test_script,
        "#!/bin/sh\ngrep -q \"hello fixed\" src/greeting.txt && echo \"TEST_PASSED\"\n",
    )
    .unwrap();
    fs::set_permissions(&test_script, fs::Permissions::from_mode(0o755)).unwrap();

    let bin_dir_raw = PathBuf::from(format!("/tmp/dc-mla-bin-{tag}-{pid}"));
    let _ = fs::remove_dir_all(&bin_dir_raw);
    fs::create_dir_all(&bin_dir_raw).unwrap();
    let bin_dir = bin_dir_raw.canonicalize().unwrap();
    let ro_bin = bin_dir.join("model-loop-agent");
    fs::copy(mla_src, &ro_bin).unwrap();
    fs::set_permissions(&ro_bin, fs::Permissions::from_mode(0o555)).unwrap();

    let name = format!("e2emla{tag}{pid}");
    let toml_text = format!("[sandbox]\nname = {name:?}\n\n{extra_toml}");
    fs::write(project.join("devcroft.toml"), &toml_text).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }

    let paths = StatePaths::new(&name).unwrap();
    let _ = fs::remove_dir_all(&paths.root);
    let _ = fs::remove_file(&paths.lifecycle_lock);

    (name, project, bin_dir, ro_bin)
}

#[test]
fn scripted_mode_edits_file_and_runs_test_inside_sandbox() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let _guard = ENV_LOCK.lock().unwrap();
    let (mla_src, _) = build_fixture_binaries();
    let exe = Path::new(env!("CARGO_BIN_EXE_devcroft"));
    // SAFETY: serialized under ENV_LOCK.
    unsafe { std::env::set_var("DEVCROFT_KEEPER_EXE", exe) };

    let (name, project, bin_dir, ro_bin) =
        prepare_project("s", mla_src, "[network]\ndefault = \"deny\"\nallow = []\n");
    let manifest_text = fs::read_to_string(project.join("devcroft.toml")).unwrap();
    let (manifest, _) = parse(&manifest_text).unwrap();
    let paths = StatePaths::new(&name).unwrap();

    let script = serde_json::json!([
        {
            "kind": "tool_calls",
            "calls": [{
                "id": "s1",
                "name": "read_file",
                "arguments": {"path": "src/greeting.txt"}
            }]
        },
        {
            "kind": "tool_calls",
            "calls": [{
                "id": "s2",
                "name": "edit_file",
                "arguments": {
                    "path": "src/greeting.txt",
                    "old_text": "hello broken",
                    "new_text": "hello fixed"
                }
            }]
        },
        {
            "kind": "tool_calls",
            "calls": [{
                "id": "s3",
                "name": "run_command",
                "arguments": {"program": "sh", "args": ["run_test.sh"]}
            }]
        },
        {
            "kind": "tool_calls",
            "calls": [{
                "id": "s4",
                "name": "report_result",
                "arguments": {"summary": "greeting fixed and test passed", "passed": true}
            }]
        },
        {
            "kind": "text",
            "content": "SANDBOX_SCRIPTED_DONE"
        }
    ]);
    fs::write(
        project.join("script.json"),
        serde_json::to_vec_pretty(&script).unwrap(),
    )
    .unwrap();

    let opts = UpOptions::default();
    let row = ReadOnlyBinRow {
        bin_dir: bin_dir.clone(),
    };
    let outcome = up_with_provider(&manifest, &project, &opts, &row);
    assert_eq!(outcome.unwrap(), UpOutcome::Started);

    let out = Command::new(exe)
        .current_dir(&project)
        .args([
            "exec",
            &name,
            "--",
            ro_bin.to_str().unwrap(),
            "--mode",
            "scripted",
            "--script",
            "script.json",
            "--prompt",
            "Fix greeting and run test",
            "--report-out",
            "report.json",
        ])
        .output()
        .unwrap();

    let greeting = fs::read_to_string(project.join("src/greeting.txt")).unwrap();
    let report_text = fs::read_to_string(project.join("report.json")).unwrap_or_default();

    let _ = down(&name);
    let _ = fs::remove_dir_all(&paths.root);
    let _ = fs::remove_file(&paths.lifecycle_lock);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&bin_dir);

    assert!(
        out.status.success(),
        "exec failed: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("SANDBOX_SCRIPTED_DONE"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(greeting, "hello fixed\n");
    let report: serde_json::Value = serde_json::from_str(&report_text).unwrap();
    assert_eq!(report["report"]["passed"].as_bool(), Some(true));
}

#[test]
fn openai_mode_edits_file_and_runs_test_through_broker_and_fake_llm_inside_sandbox() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return;
    }

    let _guard = ENV_LOCK.lock().unwrap();
    let (mla_src, fake_llm_bin) = build_fixture_binaries();
    let exe = Path::new(env!("CARGO_BIN_EXE_devcroft"));

    let (name, project, bin_dir, ro_bin) = prepare_project(
        "o",
        mla_src,
        "[network]\ndefault = \"deny\"\nallow = [\"api.openai.com\"]\n",
    );
    let pid = std::process::id();
    let fake_dir = PathBuf::from(format!("/tmp/dc-mla-fake-{pid}"));
    let _ = fs::remove_dir_all(&fake_dir);
    fs::create_dir_all(&fake_dir).unwrap();

    let synthetic_key = "sk-synthetic-mla-02";
    let scenario_path = fake_dir.join("scenario.json");
    let port_file = fake_dir.join("port.txt");
    let ca_out = fake_dir.join("ca.pem");
    let record_out = fake_dir.join("transcript.json");

    let expected_tools = ["read_file", "edit_file", "run_command", "report_result"];
    let scenario = serde_json::json!({
        "protocol": "openai-chat-completions",
        "expected_auth": {
            "header": "Authorization",
            "expected_value": format!("Bearer {synthetic_key}"),
            "forbidden_values": ["sk-phantom-"],
        },
        "forbidden_in_prompt": [synthetic_key],
        "rules": [
            {
                "id": "turn5-finish",
                "match_last_role": "tool",
                "match_last_tool_name": "report_result",
                "match_last_tool_output_contains": "recorded",
                "expected_tools": expected_tools,
                "response": {"kind": "text", "content": "SANDBOX_OPENAI_DONE"}
            },
            {
                "id": "turn4-report",
                "match_last_role": "tool",
                "match_last_tool_name": "run_command",
                "match_last_tool_output_contains": "TEST_PASSED",
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m4",
                        "name": "report_result",
                        "arguments": {"summary": "edited and tested through broker", "passed": true}
                    }]
                }
            },
            {
                "id": "turn3-test",
                "match_last_role": "tool",
                "match_last_tool_name": "edit_file",
                "match_last_tool_output_contains": "ok",
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m3",
                        "name": "run_command",
                        "arguments": {"program": "sh", "args": ["run_test.sh"]}
                    }]
                }
            },
            {
                "id": "turn2-edit",
                "match_last_role": "tool",
                "match_last_tool_name": "read_file",
                "match_last_tool_output_contains": "hello broken",
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m2",
                        "name": "edit_file",
                        "arguments": {
                            "path": "src/greeting.txt",
                            "old_text": "hello broken",
                            "new_text": "hello fixed"
                        }
                    }]
                }
            },
            {
                "id": "turn1-read",
                "match_last_role": "user",
                "match_contains": ["Fix greeting and run test"],
                "expected_tools": expected_tools,
                "response": {
                    "kind": "tool_calls",
                    "calls": [{
                        "id": "m1",
                        "name": "read_file",
                        "arguments": {"path": "src/greeting.txt"}
                    }]
                }
            }
        ]
    });
    fs::write(
        &scenario_path,
        serde_json::to_vec_pretty(&scenario).unwrap(),
    )
    .unwrap();

    let mut fake_child = Command::new(fake_llm_bin)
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
        if port_file.is_file()
            && let Ok(text) = fs::read_to_string(&port_file)
            && let Ok(p) = text.trim().parse()
        {
            break p;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fake-llm port"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    // SAFETY: serialized under ENV_LOCK.
    unsafe {
        std::env::set_var("DEVCROFT_KEEPER_EXE", exe);
        std::env::set_var("OPENAI_API_KEY", synthetic_key);
        std::env::set_var(
            "DEVCROFT_TEST_BROKER_UPSTREAM",
            format!("https://localhost:{fake_port}"),
        );
        std::env::set_var("DEVCROFT_TEST_BROKER_CA", &ca_out);
    }

    let manifest_text = fs::read_to_string(project.join("devcroft.toml")).unwrap();
    let (manifest, _) = parse(&manifest_text).unwrap();
    let paths = StatePaths::new(&name).unwrap();
    let brokers = [BrokerDecl {
        host: "api.openai.com".into(),
        header: "Authorization".into(),
        env: "OPENAI_API_KEY".into(),
        endpoint_env: "OPENAI_BASE_URL".into(),
        placeholder: Some("sk-phantom-{}".into()),
    }];
    let opts = UpOptions {
        brokers: &brokers,
        ..UpOptions::default()
    };
    let row = ReadOnlyBinRow {
        bin_dir: bin_dir.clone(),
    };

    let outcome = up_with_provider(&manifest, &project, &opts, &row);

    let env_out = Command::new(exe)
        .current_dir(&project)
        .args(["exec", &name, "--", "env"])
        .output()
        .unwrap();

    let run_out = Command::new(exe)
        .current_dir(&project)
        .args([
            "exec",
            &name,
            "--",
            ro_bin.to_str().unwrap(),
            "--mode",
            "openai",
            "--model",
            "gpt-4o",
            "--prompt",
            "Fix greeting and run test",
            "--report-out",
            "report.json",
        ])
        .output()
        .unwrap();

    let greeting = fs::read_to_string(project.join("src/greeting.txt")).unwrap();
    let report_text = fs::read_to_string(project.join("report.json")).unwrap_or_default();
    let proxy_log = fs::read_to_string(&paths.proxy_log).unwrap_or_default();

    // Ask fake-llm to shut down cleanly via its plain local port or terminate gracefully.
    let _ = fake_child.kill();
    let _ = fake_child.wait();
    let mut fake_err = String::new();
    if let Some(mut se) = fake_child.stderr.take() {
        let _ = se.read_to_string(&mut fake_err);
    }

    let transcript_text = fs::read_to_string(&record_out).unwrap_or_default();

    let _ = down(&name);
    // SAFETY: serialized under ENV_LOCK.
    unsafe {
        std::env::remove_var("DEVCROFT_TEST_BROKER_UPSTREAM");
        std::env::remove_var("DEVCROFT_TEST_BROKER_CA");
        std::env::remove_var("OPENAI_API_KEY");
    }
    let _ = fs::remove_dir_all(&paths.root);
    let _ = fs::remove_file(&paths.lifecycle_lock);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&bin_dir);
    let _ = fs::remove_dir_all(&fake_dir);

    assert_eq!(outcome.unwrap(), UpOutcome::Started);

    let env_str = String::from_utf8_lossy(&env_out.stdout);
    assert!(
        env_str.contains("OPENAI_API_KEY=sk-phantom-"),
        "expected placeholder OPENAI_API_KEY inside sandbox, got:\n{env_str}"
    );
    assert!(
        !env_str.contains(synthetic_key),
        "real synthetic key leaked into sandbox env:\n{env_str}"
    );

    assert!(
        run_out.status.success(),
        "model-loop-agent openai run failed: {}\nstdout:\n{}\nstderr:\n{}\nfake_llm stderr:\n{}\ntranscript:\n{}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr),
        fake_err,
        transcript_text
    );
    assert!(
        String::from_utf8_lossy(&run_out.stdout).contains("SANDBOX_OPENAI_DONE"),
        "{}",
        String::from_utf8_lossy(&run_out.stdout)
    );
    assert_eq!(greeting, "hello fixed\n");
    let report: serde_json::Value = serde_json::from_str(&report_text).unwrap();
    assert_eq!(report["report"]["passed"].as_bool(), Some(true));

    let transcript: serde_json::Value = serde_json::from_str(&transcript_text).unwrap();
    let violations = transcript["violations"].as_array().unwrap();
    assert!(violations.is_empty(), "fake-llm violations: {violations:?}");
    let reqs = transcript["requests"].as_array().unwrap();
    assert_eq!(reqs.len(), 5, "expected 5 turns, got {}", reqs.len());
    for req in reqs {
        assert_eq!(
            req["headers"]["authorization"].as_str(),
            Some(format!("Bearer {synthetic_key}").as_str())
        );
        let tool_names: Vec<&str> = req["tool_schemas"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        let mut sorted = tool_names.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec!["edit_file", "read_file", "report_result", "run_command"]
        );
    }
    assert!(!proxy_log.contains(synthetic_key));
}
