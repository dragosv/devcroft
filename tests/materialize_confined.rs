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

use devcroft::config::BrokerDecl;
use devcroft::lifecycle::Installer;
use devcroft::policy::{KeychainDenial, MaterializationGrants};
use devcroft::test_support::{MaterializePaths, materialize, materialize_and_attribute};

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
        host_files: Vec::new(),
        trust_store: Vec::new(),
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
            stdout: None,
        },
        &paths,
        &[],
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
        host_files: Vec::new(),
        trust_store: Vec::new(),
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
            stdout: None,
        },
        &MaterializePaths {
            staging: staging.clone(),
            temp: staging.clone(),
            log: root.0.join("log"),
            egress_log: root.0.join("egress.log"),
            proxy_socket: root.0.join("proxy.sock"),
            mount_root: root.0.join("mnt"),
        },
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("GITHUB_TOKEN"), "{err}");
    assert!(!err.to_string().contains("secret"), "{err}");
    // Refused before anything ran.
    assert!(!root.0.join("log").exists());
}

/// The value of the brokered credential in the broker test. Read by the
/// proxy from this process's environment, as `up` reads it from the shell.
const BROKER_VAR: &str = "MATERIALIZE_TEST_BROKER_TOKEN";
const SECRET: &str = "ghp_materialize-real-secret-never-inside";

/// Files under `dir` whose bytes contain `needle`.
fn files_containing(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            found.extend(files_containing(&path, needle));
        } else if kind.is_file()
            && std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
        {
            found.push(path);
        }
    }
    found
}

/// `add-confined-materialization` 1.3: a needed `[[credentials.broker]]`
/// entry gives the installer a placeholder and the route's endpoint, and
/// the value reaches nothing the installer can read or leave behind.
#[test]
fn a_brokered_host_gives_the_installer_a_placeholder_and_an_endpoint() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: no sandbox backend on this host");
        return;
    }
    let root = Root(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("materialize-broker-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    let staging = root.0.join("store/pixi/.staging/obj");
    let temp = root.0.join("store/pixi/.staging/obj.tmp");
    let state = root.0.join("state");
    for dir in [&staging, &temp, &state] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let staging = staging.canonicalize().unwrap();
    let temp = temp.canonicalize().unwrap();
    let artifact_dir = root.0.join("rt");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    devcroft::runtime::materialize(&artifact_dir, Path::new(BIN)).unwrap();
    let runtime = artifact_dir.canonicalize().unwrap().join("runtime");
    let sh = runtime.join("sh");

    // SAFETY: a name no other test in this binary reads or writes.
    unsafe { std::env::set_var(BROKER_VAR, SECRET) };
    let brokers = [BrokerDecl {
        host: "conda.example.com".into(),
        header: "Authorization".into(),
        env: BROKER_VAR.into(),
        endpoint_env: "MATERIALIZE_TEST_CHANNEL".into(),
        placeholder: Some("ghp_{}".into()),
    }];
    let grants = MaterializationGrants {
        provider: "pixi",
        staging: staging.to_string_lossy().into_owned(),
        temp: temp.to_string_lossy().into_owned(),
        inputs: Vec::new(),
        installer: sh.to_string_lossy().into_owned(),
        runtime: Some((
            devcroft::runtime::GENERATION,
            runtime.to_string_lossy().into_owned(),
        )),
        host_libraries: Vec::new(),
        host_files: Vec::new(),
        trust_store: Vec::new(),
        project_read: None,
        lock_hosts: vec!["conda.example.com".into()],
        backend_hosts: Vec::new(),
        broker_hosts: vec!["conda.example.com".into()],
        keychain: KeychainDenial::All,
    };
    let paths = MaterializePaths {
        staging: staging.clone(),
        temp,
        log: state.join("log"),
        egress_log: state.join("egress.log"),
        proxy_socket: state.join("proxy.sock"),
        mount_root: state.join("mnt"),
    };
    let (status, policy) = materialize(
        Path::new(BIN),
        &grants,
        Installer {
            program: sh,
            args: vec!["-c".into(), "env > env.txt".into()],
            env: BTreeMap::from([("PATH".to_owned(), runtime.display().to_string())]),
            stdout: None,
        },
        &paths,
        &brokers,
    )
    .unwrap();
    let log = std::fs::read_to_string(&paths.log).unwrap_or_default();
    assert!(status.success(), "log:\n{log}");

    let env = std::fs::read_to_string(staging.join("env.txt")).unwrap();
    let port = policy.network_proxy_port.expect("a proxy ran");
    assert!(
        env.lines()
            .any(|l| l == format!("MATERIALIZE_TEST_CHANNEL=http://127.0.0.1:{port}/broker0")),
        "{env}"
    );
    let placeholder = env
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{BROKER_VAR}=")))
        .unwrap_or_else(|| panic!("no placeholder: {env}"));
    assert!(
        placeholder.starts_with("ghp_") && placeholder != SECRET,
        "{placeholder}"
    );
    // The value is nowhere the installer could read or leave behind.
    assert!(files_containing(&root.0, SECRET.as_bytes()).is_empty());
    // The rendered policy names the broker, never the value.
    assert!(
        policy
            .credentials_broker
            .iter()
            .any(|b| b.value.contains("conda.example.com") && !b.value.contains(SECRET))
    );
}

#[test]
fn a_broker_for_a_host_materialization_may_not_reach_is_refused() {
    let root = Root(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("materialize-broker-refused-{}", std::process::id())),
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
        host_files: Vec::new(),
        trust_store: Vec::new(),
        project_read: None,
        lock_hosts: vec!["conda.anaconda.org".into()],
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
            env: BTreeMap::new(),
            stdout: None,
        },
        &MaterializePaths {
            staging: staging.clone(),
            temp: staging.clone(),
            log: root.0.join("log"),
            egress_log: root.0.join("egress.log"),
            proxy_socket: root.0.join("proxy.sock"),
            mount_root: root.0.join("mnt"),
        },
        &[BrokerDecl {
            host: "private.example.com".into(),
            header: "Authorization".into(),
            env: "MATERIALIZE_TEST_UNREACHED".into(),
            endpoint_env: "E".into(),
            placeholder: None,
        }],
    )
    .unwrap_err();
    assert!(err.to_string().contains("private.example.com"), "{err}");
    assert!(!root.0.join("log").exists());
}

/// 1.5: a failed installation names what the policy refused it, with the
/// rule, and otherwise blames the installer's own output; both point to
/// `devcroft logs`. The control is the same process with nothing refused.
#[test]
fn a_failed_installation_names_what_the_policy_refused() {
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: no sandbox backend on this host");
        return;
    }
    let root = Root(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("materialize-attr-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    let staging = root.0.join("store/pixi/obj");
    let temp = root.0.join("store/pixi/obj.tmp");
    let outside = root.0.join("outside");
    let state = root.0.join("state");
    for dir in [&staging, &temp, &outside, &state] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let staging = staging.canonicalize().unwrap();
    let temp = temp.canonicalize().unwrap();
    let secret = outside.canonicalize().unwrap().join("secret");
    std::fs::write(&secret, "x\n").unwrap();

    let artifact_dir = root.0.join("rt");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    devcroft::runtime::materialize(&artifact_dir, Path::new(BIN)).unwrap();
    let runtime = artifact_dir.canonicalize().unwrap().join("runtime");
    let sh = runtime.join("sh");

    let grants = MaterializationGrants {
        provider: "pixi",
        staging: staging.to_string_lossy().into_owned(),
        temp: temp.to_string_lossy().into_owned(),
        inputs: Vec::new(),
        installer: sh.to_string_lossy().into_owned(),
        runtime: Some((
            devcroft::runtime::GENERATION,
            runtime.to_string_lossy().into_owned(),
        )),
        host_libraries: Vec::new(),
        host_files: Vec::new(),
        trust_store: Vec::new(),
        project_read: None,
        lock_hosts: Vec::new(),
        backend_hosts: Vec::new(),
        broker_hosts: Vec::new(),
        keychain: KeychainDenial::All,
    };
    let paths = MaterializePaths {
        staging: staging.clone(),
        temp,
        log: state.join("log"),
        egress_log: state.join("egress.log"),
        proxy_socket: state.join("proxy.sock"),
        mount_root: state.join("mnt"),
    };
    let run = |script: &str| {
        materialize_and_attribute(
            Path::new(BIN),
            &grants,
            Installer {
                program: sh.clone(),
                args: vec!["-c".into(), script.into()],
                env: BTreeMap::from([("PATH".to_owned(), runtime.to_string_lossy().into_owned())]),
                stdout: None,
            },
            &paths,
            "pixi",
        )
        .unwrap()
    };

    // Refused: a path nothing grants, which the host has.
    let denied = run(&format!("cat '{}' && echo read", secret.display()))
        .expect("the read is refused, so the installer fails")
        .to_string();
    assert!(
        denied.starts_with("materialization: pixi's installer exited with code 1: the materialization policy refused it"),
        "{denied}"
    );
    assert!(
        denied.contains(&format!("{}: not granted by any rule", secret.display())),
        "{denied}"
    );
    assert!(
        denied.contains("devcroft.toml does not widen it"),
        "{denied}"
    );
    assert!(
        denied.contains("`devcroft logs materialize-test`"),
        "{denied}"
    );

    // The installer's own failure: nothing refused, so its output is shown.
    let own = run("echo resolving; echo 'boom: no solution' >&2; exit 3")
        .expect("exit 3 is a failure")
        .to_string();
    assert!(
        own.contains("pixi's installer exited with code 3 in materialization"),
        "{own}"
    );
    assert!(
        own.contains("so the failure is the installer's own"),
        "{own}"
    );
    assert!(own.contains("| boom: no solution"), "{own}");
    // Only this run's output: the earlier run's line is not in it.
    assert!(!own.contains("secret"), "{own}");

    // Control: the same process succeeds when nothing is refused.
    assert!(run("echo ok > done").is_none());
    assert!(staging.join("done").exists());
}
