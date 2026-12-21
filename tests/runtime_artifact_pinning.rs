//! `pin-runtime-artifact-binary` task 2.2: runtime links resolve to an
//! immutable content-addressed artifact object rather than mutable `current_exe()`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn capable_host() -> bool {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: this host has no usable Landlock/Seatbelt support");
        return false;
    }
    if !devcroft::provider::host_can_build_nix_closures() {
        eprintln!("skipping: this host cannot build nix closures");
        return false;
    }
    true
}

fn copy_nix_probe_sample(dir: &Path, sandbox_name: &str) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/nix-probe-sample");
    std::fs::create_dir_all(dir).unwrap();
    for name in [
        "devcroft.toml",
        "flake.nix",
        "flake.lock",
        "go.mod",
        "main.go",
    ] {
        let mut content = std::fs::read_to_string(src.join(name)).unwrap();
        if name == "devcroft.toml" {
            content = content.replace("nix-probe-sample", sandbox_name);
        }
        std::fs::write(dir.join(name), content).unwrap();
    }
}

fn run_dc(bin: &Path, home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

struct Cleanup {
    home: PathBuf,
    projects: Vec<PathBuf>,
    root: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let bin = Path::new(env!("CARGO_BIN_EXE_devcroft"));
        for proj in &self.projects {
            let _ = run_dc(bin, &self.home, proj, &["down"]);
            let _ = run_dc(bin, &self.home, proj, &["rm", "--yes"]);
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn runtime_object_ids(home: &Path) -> Vec<String> {
    let store = home.join(".local/share/devcroft-artifacts/runtime");
    let Ok(entries) = std::fs::read_dir(&store) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.len() == 64 && e.file_type().is_ok_and(|t| t.is_dir())).then_some(name)
        })
        .collect()
}

#[test]
fn replacing_host_devcroft_binary_keeps_running_sandbox_pinned() {
    if !capable_host() {
        return;
    }
    let root = PathBuf::from(format!(
        "/tmp/dcp-{}-{:x}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let home = root.join("h");
    let host_bin_dir = root.join("hostbin");
    let proj = root.join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&host_bin_dir).unwrap();
    let sandbox_name = format!("pinrt-{}", std::process::id());
    copy_nix_probe_sample(&proj, &sandbox_name);

    let _guard = Cleanup {
        home: home.clone(),
        projects: vec![proj.clone()],
        root: root.clone(),
    };

    let host_bin = host_bin_dir.join("devcroft");
    std::fs::copy(env!("CARGO_BIN_EXE_devcroft"), &host_bin).unwrap();
    std::fs::set_permissions(&host_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let sha = devcroft::config::load_verified_at(&proj).unwrap().sha256;
    let trust = run_dc(
        &host_bin,
        &home,
        &proj,
        &["trust", "--yes", "--sha256", &sha],
    );
    assert!(trust.status.success(), "trust failed: {trust:?}");
    let up = run_dc(&host_bin, &home, &proj, &["up"]);
    assert!(
        up.status.success(),
        "up failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );

    let ids = runtime_object_ids(&home);
    assert_eq!(ids.len(), 1, "expected 1 runtime object, got {ids:?}");
    let object_id = &ids[0];
    let pinned_bin = home
        .join(".local/share/devcroft-artifacts/runtime")
        .join(object_id)
        .join("data/devcroft")
        .canonicalize()
        .unwrap();

    let rt_dir = proj.join(".devcroft").join(&sandbox_name).join("runtime");
    assert_eq!(
        std::fs::read_link(rt_dir.join("ls"))
            .unwrap()
            .canonicalize()
            .unwrap(),
        pinned_bin
    );
    assert_eq!(
        std::fs::read_link(rt_dir.join("sh"))
            .unwrap()
            .canonicalize()
            .unwrap(),
        pinned_bin
    );

    let render = run_dc(&host_bin, &home, &proj, &["policy", "--render"]);
    assert!(render.status.success());
    let render_text = String::from_utf8_lossy(&render.stdout);
    let expected_origin = format!("runtime:gen-{}", devcroft::runtime::GENERATION);
    assert!(
        render_text
            .lines()
            .any(|l| l.contains(object_id) && l.contains(&expected_origin)),
        "policy --render missing runtime object grant:\n{render_text}"
    );

    // Atomically replace the outer `host_bin` path with a decoy executable.
    let decoy_tmp = host_bin_dir.join("devcroft.next");
    std::fs::write(&decoy_tmp, "#!/bin/sh\necho REPLACED\nexit 99\n").unwrap();
    std::fs::set_permissions(&decoy_tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&decoy_tmp, &host_bin).unwrap();

    // Inside the running sandbox, runtime `sh` and `ls` execute the pinned
    // immutable object rather than the decoy at `host_bin`.
    let ls_bin = rt_dir.join("ls");
    let sh_bin = rt_dir.join("sh");
    let exec_out = run_dc(
        Path::new(env!("CARGO_BIN_EXE_devcroft")),
        &home,
        &proj,
        &[
            "exec",
            "--",
            &sh_bin.to_string_lossy(),
            "-c",
            &format!("{} --version", ls_bin.display()),
        ],
    );
    let stdout = String::from_utf8_lossy(&exec_out.stdout);
    let stderr = String::from_utf8_lossy(&exec_out.stderr);
    assert!(
        exec_out.status.success(),
        "pinned runtime exec failed: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("(uutils coreutils)"),
        "expected uutils output from pinned object, got {stdout:?}"
    );
    assert!(!stdout.contains("REPLACED") && !stderr.contains("REPLACED"));
}

#[test]
fn two_sandboxes_share_runtime_object_until_last_is_removed() {
    if !capable_host() {
        return;
    }
    let root = PathBuf::from(format!(
        "/tmp/dcs-{}-{:x}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let home = root.join("h");
    let proj_a = root.join("proj-a");
    let proj_b = root.join("proj-b");
    std::fs::create_dir_all(&home).unwrap();
    let name_a = format!("pinshare-a-{}", std::process::id());
    let name_b = format!("pinshare-b-{}", std::process::id());
    copy_nix_probe_sample(&proj_a, &name_a);
    copy_nix_probe_sample(&proj_b, &name_b);

    let _guard = Cleanup {
        home: home.clone(),
        projects: vec![proj_a.clone(), proj_b.clone()],
        root: root.clone(),
    };

    let bin = Path::new(env!("CARGO_BIN_EXE_devcroft"));
    for (proj, label) in [(&proj_a, "A"), (&proj_b, "B")] {
        let sha = devcroft::config::load_verified_at(proj).unwrap().sha256;
        let trust = run_dc(bin, &home, proj, &["trust", "--yes", "--sha256", &sha]);
        assert!(trust.status.success(), "trust {label} failed: {trust:?}");
        let up = run_dc(bin, &home, proj, &["up"]);
        assert!(
            up.status.success(),
            "up {label} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&up.stdout),
            String::from_utf8_lossy(&up.stderr)
        );
    }

    let ids = runtime_object_ids(&home);
    assert_eq!(ids.len(), 1, "expected shared runtime object, got {ids:?}");
    let shared_id = &ids[0];
    let shared_dir = home
        .join(".local/share/devcroft-artifacts/runtime")
        .join(shared_id);

    for name in [&name_a, &name_b] {
        let meta = devcroft::lifecycle::read_meta(
            &home
                .join(".local/share/devcroft")
                .join(name)
                .join("meta.json"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta.runtime_object_id.as_deref(), Some(shared_id.as_str()));
    }

    let rm_a = run_dc(bin, &home, &proj_a, &["rm", "--yes"]);
    assert!(rm_a.status.success());
    assert!(
        shared_dir.is_dir(),
        "removing first consumer must keep shared runtime object"
    );

    let rm_b = run_dc(bin, &home, &proj_b, &["rm", "--yes"]);
    assert!(rm_b.status.success());
    assert!(
        !shared_dir.exists(),
        "removing last consumer must sweep shared runtime object"
    );
}
