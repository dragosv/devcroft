//! `add-confined-materialization` 1.2: the `__materialize` process restricts
//! itself before the installer starts, and the installer gets only the
//! environment it was handed. Each denial has a permitted control in the
//! same run (CLAUDE.md, "Verify what ran").
//!
//! The installer is devcroft's runtime shell running a script, so the test
//! needs no provider. Everything lives under `CARGO_TARGET_TMPDIR`, inside
//! the checkout, which the materialization policy never grants.
#![cfg(feature = "test-support")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use devcroft::lifecycle::Installer;
use devcroft::policy::{KeychainDenial, MaterializationGrants};
use devcroft::test_support::{MaterializePaths, materialize};

const BIN: &str = env!("CARGO_BIN_EXE_devcroft");

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn results(staging: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(staging.join("results"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

#[test]
fn the_installer_writes_its_staging_directory_and_nothing_else() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: no sandbox backend on this host");
        return;
    }
    let root = Root(
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("materialize-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    let store = root.0.join("store/mise");
    let staging = store.join(".staging/obj");
    let temp = store.join(".staging/obj.tmp");
    let other = store.join("other-object");
    let outside = root.0.join("outside");
    let inputs = root.0.join("inputs");
    let state = root.0.join("state");
    for dir in [&staging, &temp, &other, &outside, &inputs, &state] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let staging = staging.canonicalize().unwrap();
    let temp = temp.canonicalize().unwrap();
    let other = other.canonicalize().unwrap();
    let outside = outside.canonicalize().unwrap();
    let input = inputs.canonicalize().unwrap().join("mise.lock");
    std::fs::write(&input, "lockfile_version = 4\n").unwrap();
    std::fs::write(other.join("bin"), "published\n").unwrap();

    let artifact_dir = root.0.join("rt");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    devcroft::runtime::materialize(&artifact_dir, Path::new(BIN)).unwrap();
    let runtime = artifact_dir.canonicalize().unwrap().join("runtime");
    let sh = runtime.join("sh");

    let host_home = std::env::var("HOME").unwrap();
    let script = r#"
set +e
r() { echo "$1=$2" >> results; }
echo built > object-file; r object $?
echo t > "$TMPDIR/t"; r temp $?
echo x > "$OTHER/planted" 2>/dev/null; r other $?
echo x > "$OUTSIDE/planted" 2>/dev/null; r outside $?
cat "$INPUT" > /dev/null; r input $?
echo x >> "$INPUT" 2>/dev/null; r input_write $?
ls "$HOST_HOME" > /dev/null 2>&1; r host_home $?
env > env.txt
exit 7
"#;
    let env = BTreeMap::from(
        [
            ("PATH", runtime.to_str().unwrap()),
            ("HOME", staging.join("home").to_str().unwrap()),
            ("OTHER", other.to_str().unwrap()),
            ("OUTSIDE", outside.to_str().unwrap()),
            ("INPUT", input.to_str().unwrap()),
            ("HOST_HOME", host_home.as_str()),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let grants = MaterializationGrants {
        provider: "mise",
        staging: staging.to_string_lossy().into_owned(),
        temp: temp.to_string_lossy().into_owned(),
        inputs: vec![input.to_string_lossy().into_owned()],
        installer: sh.to_string_lossy().into_owned(),
        runtime: Some((
            devcroft::runtime::GENERATION,
            runtime.to_string_lossy().into_owned(),
        )),
        host_libraries: Vec::new(),
        project_read: None,
        lock_hosts: vec!["example.com".into()],
        backend_hosts: Vec::new(),
        broker_hosts: Vec::new(),
        keychain: KeychainDenial::All,
    };
    let paths = MaterializePaths {
        staging: staging.clone(),
        temp: temp.clone(),
        log: state.join("log"),
        egress_log: state.join("egress.log"),
        proxy_socket: state.join("proxy.sock"),
        mount_root: state.join("mnt"),
    };
    let (status, policy) = materialize(
        Path::new(BIN),
        &grants,
        Installer {
            program: sh.clone(),
            args: vec!["-c".into(), script.into()],
            env,
        },
        &paths,
    )
    .unwrap();
    let log = std::fs::read_to_string(&paths.log).unwrap_or_default();
    // The installer's own status comes back.
    assert_eq!(status.code(), Some(7), "log:\n{log}");

    let r = results(&staging);
    // Permitted controls.
    assert_eq!(
        r.get("object").map(String::as_str),
        Some("0"),
        "{r:?}\n{log}"
    );
    assert_eq!(r.get("temp").map(String::as_str), Some("0"), "{r:?}\n{log}");
    assert_eq!(
        r.get("input").map(String::as_str),
        Some("0"),
        "{r:?}\n{log}"
    );
    // Denied.
    // Each was attempted, and failed: a missing line is a script that never
    // got there, which proves nothing.
    for denied in ["other", "outside", "input_write", "host_home"] {
        let code = r
            .get(denied)
            .unwrap_or_else(|| panic!("{denied} never ran: {r:?}\n{log}"));
        assert_ne!(code, "0", "{denied} was permitted: {r:?}\n{log}");
    }
    eprintln!("materialize results: {r:?}");
    assert!(!other.join("planted").exists());
    assert!(!outside.join("planted").exists());
    assert_eq!(
        std::fs::read_to_string(&input).unwrap(),
        "lockfile_version = 4\n"
    );

    // Exactly the environment it was handed, plus the proxy and TMPDIR.
    let env = std::fs::read_to_string(staging.join("env.txt")).unwrap();
    assert!(!env.contains("DEVCROFT_"), "{env}");
    assert!(
        env.lines()
            .any(|l| l == format!("HOME={}", staging.join("home").display())),
        "{env}"
    );
    assert!(
        env.lines()
            .any(|l| l == format!("TMPDIR={}", temp.display())),
        "{env}"
    );
    assert!(
        env.lines().any(|l| l.starts_with("HTTPS_PROXY=http://")),
        "{env}"
    );
    // The proxy that ran is the one the policy names, and it is gone.
    assert!(policy.network_proxy_port.is_some());
    assert!(!paths.proxy_socket.exists());
}

#[test]
fn a_credential_is_never_handed_to_an_installer() {
    let root = Root(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("materialize-cred-{}", std::process::id())),
    );
    let staging = root.0.join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    let grants = MaterializationGrants {
        provider: "pixi",
        staging: staging.to_string_lossy().into_owned(),
        temp: staging.to_string_lossy().into_owned(),
        inputs: Vec::new(),
        installer: "/nonexistent".into(),
        runtime: None,
        host_libraries: Vec::new(),
        project_read: None,
        lock_hosts: Vec::new(),
        backend_hosts: Vec::new(),
        broker_hosts: Vec::new(),
        keychain: KeychainDenial::All,
    };
    let err = materialize(
        Path::new(BIN),
        &grants,
        Installer {
            program: "/nonexistent".into(),
            args: Vec::new(),
            env: BTreeMap::from([("GITHUB_TOKEN".to_owned(), "secret".to_owned())]),
        },
        &MaterializePaths {
            staging: staging.clone(),
            temp: staging.clone(),
            log: root.0.join("log"),
            egress_log: root.0.join("egress.log"),
            proxy_socket: root.0.join("proxy.sock"),
            mount_root: root.0.join("mnt"),
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("GITHUB_TOKEN"), "{err}");
    assert!(!err.to_string().contains("secret"), "{err}");
    // Refused before anything ran.
    assert!(!root.0.join("log").exists());
}
