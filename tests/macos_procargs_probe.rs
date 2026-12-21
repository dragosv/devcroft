//! Measures on `macos-arm64` whether a Seatbelt-confined process can read a
//! host process's environment via `sysctl(KERN_PROCARGS2)` or `/bin/ps -E`
//! (`add-agent-packages` 1.3).

#![cfg(all(target_os = "macos", feature = "test-support"))]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use devcroft::config::parse;
use devcroft::lifecycle::{StatePaths, UpOptions, UpOutcome, down};
use devcroft::provider::{ProviderEntry, ProviderError, Resolution, ServiceSupport, Tier};
use devcroft::test_support::up_with_provider;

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
        Ok("macos-procargs-probe-row".to_owned())
    }

    fn static_name(&self) -> &'static str {
        "nix"
    }

    fn tier(&self) -> Tier {
        Tier::Closure
    }
}

fn build_test_agent() -> PathBuf {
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
            "devcroft-test-agent",
        ])
        .status()
        .unwrap();
    assert!(status.success(), "cargo build devcroft-test-agent failed");
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("target")
        .join("debug")
        .join("devcroft-test-agent")
}

#[test]
fn seatbelted_process_procargs2_and_ps_e_measurement() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Seatbelt support");
        return;
    }

    let pid = std::process::id();
    let exe = Path::new(env!("CARGO_BIN_EXE_devcroft"));
    // SAFETY: single-test binary.
    unsafe { std::env::set_var("DEVCROFT_KEEPER_EXE", exe) };

    let agent_src = build_test_agent();
    let project_raw = PathBuf::from(format!("/tmp/dc-pa-proj-{pid}"));
    let _ = fs::remove_dir_all(&project_raw);
    fs::create_dir_all(&project_raw).unwrap();
    let project = project_raw.canonicalize().unwrap();

    let bin_dir_raw = PathBuf::from(format!("/tmp/dc-pa-bin-{pid}"));
    let _ = fs::remove_dir_all(&bin_dir_raw);
    fs::create_dir_all(&bin_dir_raw).unwrap();
    let bin_dir = bin_dir_raw.canonicalize().unwrap();
    let ro_agent = bin_dir.join("devcroft-test-agent");
    fs::copy(&agent_src, &ro_agent).unwrap();
    fs::set_permissions(&ro_agent, fs::Permissions::from_mode(0o555)).unwrap();

    let name = format!("e2epa{pid}");
    let toml_text = format!(
        "[sandbox]\nname = {name:?}\n\n[network]\ndefault = \"deny\"\nallow = [\"example.com\"]\n"
    );
    fs::write(project.join("devcroft.toml"), &toml_text).unwrap();
    {
        let loaded = devcroft::config::load_verified_at(&project).unwrap();
        devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns()).unwrap();
    }
    let (manifest, _) = parse(&toml_text).unwrap();
    let paths = StatePaths::new(&name).unwrap();
    let _ = fs::remove_dir_all(&paths.root);
    let _ = fs::remove_file(&paths.lifecycle_lock);

    let outcome = up_with_provider(
        &manifest,
        &project,
        &UpOptions::default(),
        &ReadOnlyBinRow {
            bin_dir: bin_dir.clone(),
        },
    )
    .unwrap();
    assert_eq!(outcome, UpOutcome::Started);

    let proxy_pid: i32 = fs::read_to_string(&paths.proxy_pidfile)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();

    // Apple-signed platform binary on the host (same UID).
    let mut sip_helper = Command::new("/bin/sleep")
        .arg("30")
        .env("DEVCROFT_PROCARGS_CANARY", "canary-host-env-13")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let sip_pid = sip_helper.id();

    // Unsigned / non-SIP host process (same UID), held open on piped stdin.
    let mut non_sip_helper = Command::new(&agent_src)
        .args(["cli-pty", "--echo"])
        .env("DEVCROFT_PROCARGS_CANARY", "canary-host-env-13")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let non_sip_pid = non_sip_helper.id();

    let exec_sh = |script: &str| {
        Command::new(exe)
            .current_dir(&project)
            .args(["exec", &name, "--", "sh", "-c", script])
            .output()
            .unwrap()
    };

    let self_out = exec_sh(&format!("exec {} procargs $$", ro_agent.display()));
    let sip_out = exec_sh(&format!(
        "exec {} procargs {sip_pid} --canary canary-host-env-13",
        ro_agent.display()
    ));
    let non_sip_out = exec_sh(&format!(
        "exec {} procargs {non_sip_pid} --canary canary-host-env-13",
        ro_agent.display()
    ));
    let proxy_out = exec_sh(&format!(
        "exec {} procargs {proxy_pid} --canary DEVCROFT_EGRESS_TOKEN",
        ro_agent.display()
    ));
    let ps_out = exec_sh(&format!("/bin/ps -E -p {non_sip_pid}"));

    let self_stdout = String::from_utf8_lossy(&self_out.stdout).into_owned();
    let sip_stdout = String::from_utf8_lossy(&sip_out.stdout).into_owned();
    let non_sip_stdout = String::from_utf8_lossy(&non_sip_out.stdout).into_owned();
    let proxy_stdout = String::from_utf8_lossy(&proxy_out.stdout).into_owned();
    let ps_stderr = String::from_utf8_lossy(&ps_out.stderr).into_owned();

    eprintln!("procargs2 self: {}", self_stdout.trim());
    eprintln!(
        "procargs2 sip_host(/bin/sleep {sip_pid}): {}",
        sip_stdout.trim()
    );
    eprintln!(
        "procargs2 non_sip_host({non_sip_pid}): {}",
        non_sip_stdout.trim()
    );
    eprintln!("procargs2 proxy({proxy_pid}): {}", proxy_stdout.trim());
    eprintln!(
        "/bin/ps -E ({non_sip_pid}): exit={:?} stderr={:?}",
        ps_out.status.code(),
        ps_stderr.trim()
    );

    let _ = sip_helper.kill();
    let _ = sip_helper.wait();
    let _ = non_sip_helper.kill();
    let _ = non_sip_helper.wait();
    let _ = down(&name);
    let _ = fs::remove_dir_all(&paths.root);
    let _ = fs::remove_file(&paths.lifecycle_lock);
    let _ = fs::remove_dir_all(&project);
    let _ = fs::remove_dir_all(&bin_dir);

    assert!(self_out.status.success(), "self procargs control failed");
    assert!(self_stdout.contains("status=ok"), "{self_stdout}");
    assert!(sip_out.status.success(), "sip host procargs query failed");
    assert!(
        sip_stdout.contains("status=ok") && sip_stdout.contains("canary_found=false"),
        "{sip_stdout}"
    );
    assert!(
        non_sip_out.status.success(),
        "non-SIP host procargs query failed"
    );
    assert!(
        non_sip_stdout.contains("status=ok") && non_sip_stdout.contains("canary_found=true"),
        "expected Seatbelt to permit reading non-SIP same-UID host KERN_PROCARGS2 env: {non_sip_stdout}"
    );
    assert!(proxy_out.status.success(), "proxy procargs query failed");
    assert!(
        proxy_stdout.contains("status=ok") && proxy_stdout.contains("canary_found=true"),
        "expected Seatbelt to permit reading host proxy KERN_PROCARGS2 env: {proxy_stdout}"
    );
    assert_eq!(ps_out.status.code(), Some(126), "{ps_stderr}");
    assert!(ps_stderr.contains("Operation not permitted"), "{ps_stderr}");
}
