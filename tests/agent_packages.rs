//! Integration tests for `add-agent-packages` tasks 2.1–2.3:
//! bounded HTTPS fetch (stalls, redirects, checksum mismatches), safe archive
//! extraction, explicit install pins, store leases, concurrency with sweeps,
//! and host/wrong-side CLI behaviour — all deterministic without network skips.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rustls::RootCertStore;
use rustls::pki_types::PrivateKeyDer;
use sha2::{Digest, Sha256};

use devcroft::agent_package::abi::HostPlatform;
use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::extract::ExtractLimits;
use devcroft::agent_package::fetch::FetchLimits;
use devcroft::agent_package::recipe::{CpuArch, LinuxLibc, OsVersion, RecipeSource, parse_recipe};
use devcroft::agent_package::store::{AgentStore, MaterializeOptions};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devcroft-agent-pkg-it-{tag}-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TlsFixture {
    roots: Arc<RootCertStore>,
    config: Arc<rustls::ServerConfig>,
}

fn tls_fixture() -> TlsFixture {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let ca_issuer = rcgen::Issuer::new(ca_params, ca_key);

    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf =
        rcgen::CertificateParams::new(vec!["127.0.0.1".to_string(), "localhost".to_string()])
            .unwrap()
            .signed_by(&leaf_key, &ca_issuer)
            .unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();

    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        )
        .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    TlsFixture {
        roots: Arc::new(roots),
        config: Arc::new(config),
    }
}

enum ServerBehavior {
    StallAfterHeaders,
    Redirect(String),
    Bytes(Vec<u8>),
    RedirectLoop(usize),
}

fn spawn_https_server(
    tls: &TlsFixture,
    handler: impl Fn(&str) -> ServerBehavior + Send + Sync + 'static,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Arc::clone(&tls.config);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut tcp) = incoming else { break };
            let cfg = Arc::clone(&config);
            let h = Arc::clone(&handler);
            thread::spawn(move || {
                let Ok(mut conn) = rustls::ServerConnection::new(cfg) else {
                    return;
                };
                let mut stream = rustls::Stream::new(&mut conn, &mut tcp);
                let mut req_buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut req_buf) else {
                    return;
                };
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let path = req_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                match h(path) {
                    ServerBehavior::StallAfterHeaders => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
                        );
                        let _ = stream.flush();
                        // Hold connection open past short test stall timeout.
                        thread::sleep(Duration::from_secs(3));
                    }
                    ServerBehavior::Redirect(loc) => {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    ServerBehavior::RedirectLoop(step) => {
                        let next = format!("/hop-{}", step + 1);
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    ServerBehavior::Bytes(body) => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                }
            });
        }
    });

    port
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn host_compatible_executable_bytes(host: &HostPlatform) -> Vec<u8> {
    if host.linux_libc.is_none() {
        let cputype = match host.arch {
            CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
            CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
        };
        let minos = 13u32 << 16; // 13.0 (major << 16 | minor)
        let cmdsize = 24u32;
        let mut b = Vec::with_capacity(32 + cmdsize as usize);
        b.extend_from_slice(&0xFEED_FACFu32.to_le_bytes());
        b.extend_from_slice(&cputype.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&cmdsize.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&object::macho::LC_BUILD_VERSION.to_le_bytes());
        b.extend_from_slice(&cmdsize.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&minos.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b
    } else {
        let e_machine = match host.arch {
            CpuArch::Aarch64 => object::elf::EM_AARCH64,
            CpuArch::X86_64 => object::elf::EM_X86_64,
        };
        let mut out = vec![0u8; 64];
        out[0..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&2u16.to_le_bytes());
        out[18..20].copy_from_slice(&e_machine.to_le_bytes());
        out[20..24].copy_from_slice(&1u32.to_le_bytes());
        out[52..54].copy_from_slice(&64u16.to_le_bytes());
        out
    }
}

fn build_single_tar_gz(name: &[u8], body: &[u8]) -> Vec<u8> {
    let mut tar = Vec::new();
    let mut hdr = [0u8; 512];
    hdr[..name.len()].copy_from_slice(name);
    hdr[100..108].copy_from_slice(b"0000755\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let sz = format!("{:011o}\0", body.len());
    hdr[124..136].copy_from_slice(sz.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let csum = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(csum.as_bytes());
    tar.extend_from_slice(&hdr);
    if !body.is_empty() {
        tar.extend_from_slice(body);
        let pad = (512 - (body.len() % 512)) % 512;
        tar.extend(std::iter::repeat_n(0u8, pad));
    }
    tar.extend_from_slice(&[0u8; 1024]);

    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

fn recipe_toml_for_host(
    name: &str,
    version: &str,
    url: &str,
    sha256: &str,
    host: &HostPlatform,
) -> String {
    let libc_line = match host.linux_libc {
        Some(LinuxLibc::Gnu) => "libc = \"gnu\"\n",
        Some(LinuxLibc::Musl) => "libc = \"musl\"\n",
        Some(LinuxLibc::Static) => "libc = \"static\"\n",
        None => "",
    };
    let min_os = if host.linux_libc.is_none() {
        "13.0"
    } else {
        "0.0"
    };
    format!(
        r#"schema_version = 1
name = "{name}"
version = "{version}"
acp = false
state_paths = [".config/{name}"]
hosts = ["api.example.com"]
default_auth = "api-key"

[components]
{name} = "{version}"

[entrypoints]
interactive = ["bin/agent"]

[auth.api-key.broker]
host = "api.example.com"
header = "authorization"
env = "TEST_KEY"
endpoint_env = "TEST_ENDPOINT"

[[platforms.{plat}.artifacts]]
url = "{url}"
sha256 = "sha256:{sha256}"
layout = "archive"
archive_format = "tar.gz"
arch = "{arch}"
min_os = "{min_os}"
{libc_line}
"#,
        plat = host.platform_id,
        arch = host.arch.as_str(),
    )
}

#[test]
fn stalled_https_server_fails_cleans_staging_and_leaves_store_unlocked() {
    let dir = scratch("stall");
    let store = AgentStore::open_at(dir.join("store"));
    let tls = tls_fixture();
    let port = spawn_https_server(&tls, |_| ServerBehavior::StallAfterHeaders);
    let host = HostPlatform::current().unwrap();

    let toml = recipe_toml_for_host(
        "stall-agent",
        "1.0.0",
        &format!("https://127.0.0.1:{port}/stall.tar.gz"),
        &"a".repeat(64),
        &host,
    );
    let loaded = parse_recipe(&toml, RecipeSource::Embedded).unwrap();
    let resolved = loaded.resolve(&host.platform_id, None).unwrap();

    let opts = MaterializeOptions {
        fetch_limits: FetchLimits {
            stall_timeout: Duration::from_millis(250),
            total_timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        custom_roots: Some(tls.roots),
        host: Some(host),
        ..MaterializeOptions::default()
    };

    let err = store.materialize(resolved, &opts).err().unwrap();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("stall timeout"), "{err}");

    let entries = store.list_entries().unwrap();
    assert!(
        entries.is_empty(),
        "nothing should be published: {entries:?}"
    );
    let staging = dir.join("store/.staging");
    if staging.exists() {
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    }
    // Exclusive sweep succeeds immediately after failure (no held locks).
    store.sweep(&BTreeSet::new()).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn off_https_redirect_and_redirect_limit_fail_without_publishing() {
    let dir = scratch("redirects");
    let store = AgentStore::open_at(dir.join("store"));
    let tls = tls_fixture();
    let port = spawn_https_server(&tls, |path| {
        if path == "/off-https" {
            ServerBehavior::Redirect("http://127.0.0.1:9/evil".to_string())
        } else if let Some(n) = path.strip_prefix("/hop-") {
            let step: usize = n.parse().unwrap_or(0);
            ServerBehavior::RedirectLoop(step)
        } else {
            ServerBehavior::RedirectLoop(0)
        }
    });
    let host = HostPlatform::current().unwrap();

    for (tag, path, needle) in [
        ("off-https", "/off-https", "non-HTTPS"),
        ("limit", "/hop-0", "redirect limit"),
    ] {
        let toml = recipe_toml_for_host(
            &format!("redir-{tag}"),
            "1.0.0",
            &format!("https://127.0.0.1:{port}{path}"),
            &"b".repeat(64),
            &host,
        );
        let resolved = parse_recipe(&toml, RecipeSource::Embedded)
            .unwrap()
            .resolve(&host.platform_id, None)
            .unwrap();
        let opts = MaterializeOptions {
            fetch_limits: FetchLimits {
                max_redirects: 2,
                ..FetchLimits::default()
            },
            custom_roots: Some(Arc::clone(&tls.roots)),
            host: Some(host.clone()),
            ..MaterializeOptions::default()
        };
        let err = store.materialize(resolved, &opts).err().unwrap();
        assert_eq!(err.layer(), "provider", "{tag}: {err}");
        assert!(err.to_string().contains(needle), "{tag}: {err}");
        assert!(store.list_entries().unwrap().is_empty());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn checksum_mismatch_unsafe_entry_and_bomb_over_https_publish_nothing() {
    let dir = scratch("bad-payloads");
    let store = AgentStore::open_at(dir.join("store"));
    let tls = tls_fixture();
    let host = HostPlatform::current().unwrap();

    let exe = host_compatible_executable_bytes(&host);
    let good_tar = build_single_tar_gz(b"bin/agent", &exe);
    let escape_tar = build_single_tar_gz(b"../escape", &exe);
    let escape_sha = sha256_hex(&escape_tar);
    let bomb_tar = build_single_tar_gz(b"bin/agent", &vec![0u8; 256 * 1024]);
    let bomb_sha = sha256_hex(&bomb_tar);

    let port = spawn_https_server(&tls, move |path| match path {
        "/mismatch.tar.gz" => ServerBehavior::Bytes(good_tar.clone()),
        "/escape.tar.gz" => ServerBehavior::Bytes(escape_tar.clone()),
        "/bomb.tar.gz" => ServerBehavior::Bytes(bomb_tar.clone()),
        _ => ServerBehavior::Bytes(Vec::new()),
    });

    for (label, path, sha, needle) in [
        (
            "mismatch",
            "/mismatch.tar.gz",
            "c".repeat(64),
            "checksum mismatch",
        ),
        ("escape", "/escape.tar.gz", escape_sha, "unsafe"),
        ("bomb", "/bomb.tar.gz", bomb_sha, "ratio"),
    ] {
        let toml = recipe_toml_for_host(
            &format!("bad-{label}"),
            "1.0.0",
            &format!("https://127.0.0.1:{port}{path}"),
            &sha,
            &host,
        );
        let resolved = parse_recipe(&toml, RecipeSource::Embedded)
            .unwrap()
            .resolve(&host.platform_id, None)
            .unwrap();
        let opts = MaterializeOptions {
            extract_limits: ExtractLimits {
                max_entry_ratio: 50,
                max_total_ratio: 50,
                ratio_grace_bytes: 32 * 1024,
                ..ExtractLimits::default()
            },
            custom_roots: Some(Arc::clone(&tls.roots)),
            host: Some(host.clone()),
            ..MaterializeOptions::default()
        };
        let err = store.materialize(resolved, &opts).err().unwrap();
        assert_eq!(err.layer(), "provider", "{label}: {err}");
        assert!(err.to_string().contains(needle), "{label}: {err}");
        assert!(store.list_entries().unwrap().is_empty());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn explicit_install_pins_shared_objects_same_version_coexistence_and_concurrency() {
    let dir = scratch("store-lifecycle");
    let store = AgentStore::open_at(dir.join("store"));
    let tls = tls_fixture();
    let host = HostPlatform::current().unwrap();

    let exe_a = host_compatible_executable_bytes(&host);
    let tar_a = build_single_tar_gz(b"bin/agent", &exe_a);
    let sha_a = sha256_hex(&tar_a);

    let mut exe_b = exe_a.clone();
    exe_b.extend_from_slice(b"variant-b");
    let tar_b = build_single_tar_gz(b"bin/agent", &exe_b);
    let sha_b = sha256_hex(&tar_b);

    let port = spawn_https_server(&tls, move |path| match path {
        "/a.tar.gz" => ServerBehavior::Bytes(tar_a.clone()),
        "/b.tar.gz" => ServerBehavior::Bytes(tar_b.clone()),
        _ => ServerBehavior::Bytes(Vec::new()),
    });

    let recipe_a_toml = recipe_toml_for_host(
        "agent-shared",
        "1.0.0",
        &format!("https://127.0.0.1:{port}/a.tar.gz"),
        &sha_a,
        &host,
    );
    let recipe_b_toml = recipe_toml_for_host(
        "agent-shared",
        "1.0.0",
        &format!("https://127.0.0.1:{port}/b.tar.gz"),
        &sha_b,
        &host,
    );

    let opts = MaterializeOptions {
        custom_roots: Some(Arc::clone(&tls.roots)),
        host: Some(host.clone()),
        ..MaterializeOptions::default()
    };

    // 1. Two sandboxes sharing one materialized (unpinned) object.
    let res_a = parse_recipe(&recipe_a_toml, RecipeSource::Embedded)
        .unwrap()
        .resolve(&host.platform_id, None)
        .unwrap();
    let mat_a = store.materialize(res_a.clone(), &opts).unwrap();
    let obj_id_a = mat_a.object_id.clone();
    // Read-only permissions enforced inside published content dir.
    let mode = std::fs::metadata(mat_a.content_dir.join("bin/agent"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o222, 0);
    // Test that the shared lease blocks sweep until released (simulating `up` recording Meta).
    let (tx, rx) = mpsc::channel();
    let sweep_store = store.clone();
    let keep_ref = obj_id_a.clone();
    let sweeper = thread::spawn(move || {
        sweep_store.sweep(&BTreeSet::from([keep_ref])).unwrap();
        tx.send(()).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "sweep must wait for materialize lease"
    );
    drop(mat_a);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("sweep completes once lease is released");
    sweeper.join().unwrap();
    assert!(store.root().join(&obj_id_a).is_dir());

    // Dropping down from two sandboxes to one keeps the shared object; zero sweeps it.
    store.sweep(&BTreeSet::from([obj_id_a.clone()])).unwrap();
    assert!(store.root().join(&obj_id_a).is_dir());
    store.sweep(&BTreeSet::new()).unwrap();
    assert!(!store.root().join(&obj_id_a).exists());

    // 2. Two different objects with the same recipe name + version coexist when installed.
    let cat1 = Catalog {
        recipes: vec![parse_recipe(&recipe_a_toml, RecipeSource::Embedded).unwrap()],
    };
    let cat2 = Catalog {
        recipes: vec![
            parse_recipe(
                &recipe_b_toml,
                RecipeSource::User("/tmp/user-dupe.toml".into()),
            )
            .unwrap(),
        ],
    };
    let pin1 = store
        .install(&cat1, "agent-shared", None, None, &opts)
        .unwrap();
    let pin2 = store
        .install(&cat2, "agent-shared", None, None, &opts)
        .unwrap();
    assert_ne!(pin1.object_id, pin2.object_id);
    assert!(store.root().join(&pin1.object_id).is_dir());
    assert!(store.root().join(&pin2.object_id).is_dir());

    // Unrelated sweep leaves both pinned objects intact.
    store.sweep(&BTreeSet::new()).unwrap();
    assert_eq!(store.pinned_object_ids().unwrap().len(), 2);

    // 3. Uninstall removes pins and sweeps unreferenced objects.
    let removed = store
        .uninstall("agent-shared", Some("1.0.0"), &BTreeSet::new())
        .unwrap();
    assert_eq!(removed.len(), 2);
    assert!(store.list_entries().unwrap().is_empty());

    // 4. Concurrent install + sweep race leaves a valid pinned object.
    let mut handles = Vec::new();
    for i in 0..4 {
        let s = store.clone();
        let c = if i % 2 == 0 {
            cat1.clone()
        } else {
            cat2.clone()
        };
        let o = opts.clone();
        handles.push(thread::spawn(move || {
            let _ = s.install(&c, "agent-shared", None, None, &o).unwrap();
        }));
    }
    let s_sweep = store.clone();
    let sweeper = thread::spawn(move || {
        for _ in 0..5 {
            s_sweep.sweep(&BTreeSet::new()).unwrap();
        }
    });
    for h in handles {
        h.join().unwrap();
    }
    sweeper.join().unwrap();
    let pins = store.list_pins().unwrap();
    assert!(!pins.is_empty());
    for pin in pins {
        assert!(
            store
                .root()
                .join(&pin.object_id)
                .join("complete.sha256")
                .is_file(),
            "pin {} references missing object",
            pin.object_id
        );
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cli_agent_list_help_and_wrong_side_enforcement() {
    let bin = env!("CARGO_BIN_EXE_devcroft");
    let dir = scratch("cli-agent");
    let host_home = dir.join("host-home");
    let xdg_dir = dir.join("xdg");
    let user_agents = xdg_dir.join("devcroft/agents");
    std::fs::create_dir_all(&host_home).unwrap();
    std::fs::create_dir_all(&user_agents).unwrap();

    let host = HostPlatform::current().unwrap();
    let user_toml = recipe_toml_for_host(
        "user-custom",
        "0.1.0",
        "https://example.invalid/u.tar.gz",
        &"d".repeat(64),
        &host,
    );
    std::fs::write(user_agents.join("user-custom.toml"), user_toml).unwrap();
    // A recipe that re-signs its macOS artifact (`add-agent-adhoc-resign` 3.3).
    if host.linux_libc.is_none() {
        let resigned = recipe_toml_for_host(
            "user-resigned",
            "0.1.0",
            "https://example.invalid/r.tar.gz",
            &"e".repeat(64),
            &host,
        )
        .replace(
            "min_os = \"13.0\"\n",
            "min_os = \"13.0\"\nmacos_signature = \"adhoc\"\n",
        );
        std::fs::write(user_agents.join("user-resigned.toml"), resigned).unwrap();
    }

    // 1. `--help` lists host agent commands.
    let help = Command::new(bin)
        .arg("--help")
        .env("HOME", &host_home)
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    for needle in [
        "agents (host)",
        "agent list",
        "agent install",
        "agent uninstall",
        "agent run",
        "--agent-upgrade",
    ] {
        assert!(
            help_out.contains(needle),
            "help missing `{needle}`:\n{help_out}"
        );
    }

    // 2. `agent list` runs outside any sandbox and lists embedded + XDG user recipes.
    let list = Command::new(bin)
        .args(["agent", "list"])
        .env("HOME", &host_home)
        .env("XDG_CONFIG_HOME", &xdg_dir)
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&list.stderr)
    );
    let stdout = String::from_utf8_lossy(&list.stdout);
    // Versions come from the embedded catalog, which `--bump` moves.
    for recipe in devcroft::agent_package::embedded::load_embedded_recipes().unwrap() {
        let shown = format!("{} {} [embedded]", recipe.name, recipe.version);
        assert!(stdout.contains(&shown), "missing {shown}: {stdout}");
    }
    assert!(stdout.contains("user-custom 0.1.0 [user ("), "{stdout}");
    for line in stdout.lines() {
        let marked = line.contains("re-signed (ad-hoc)");
        // The embedded recipes whose macOS binary is hardened without
        // `allow-dyld-environment-variables` re-sign on `macos-arm64` only
        // (`add-agent-recipe-matrix` 1.2). Amp carries the entitlement;
        // Copilot, a Node SEA, aborts once an inserted library loads, so neither
        // does.
        let embedded_resigned = ["claude-code ", "codex ", "crush "];
        let expected = line.starts_with("user-resigned ")
            || (embedded_resigned.iter().any(|p| line.starts_with(p))
                && host.platform_id == "macos-arm64");
        assert_eq!(marked, expected, "{line}");
        if marked {
            assert!(
                line.ends_with(&format!("re-signed (ad-hoc) on {}", host.platform_id)),
                "{line}"
            );
        }
    }
    if host.linux_libc.is_none() {
        assert!(stdout.contains("user-resigned 0.1.0"), "{stdout}");
    }

    // 3. Wrong-side: host command inside simulated sandbox HOME fails at config (exit 2).
    let sb_home = dir.join("proj/.devcroft/default/home");
    std::fs::create_dir_all(&sb_home).unwrap();
    for args in [
        vec!["agent", "list"],
        vec!["agent", "install", "goose"],
        vec!["agent", "uninstall", "goose"],
        vec!["agent", "run", "goose"],
    ] {
        let out = Command::new(bin)
            .args(&args)
            .env("HOME", &sb_home)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("config:") && err.contains("cannot run inside a sandbox"),
            "{args:?}: {err}"
        );
    }

    // 4. Wrong-side: in-sandbox command on host fails at config (exit 2).
    let host_only = Command::new(bin)
        .args(["agent", "progress", "hi"])
        .env("HOME", &host_home)
        .output()
        .unwrap();
    assert_eq!(host_only.status.code(), Some(2));
    let err = String::from_utf8_lossy(&host_only.stderr);
    assert!(
        err.contains("config:") && err.contains("not inside a devcroft sandbox"),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// A hardened, certificate-signed-looking arm64/x86_64 executable that
/// passes the header check: `LC_BUILD_VERSION` (minos 13.0) and an
/// `LC_CODE_SIGNATURE` region holding a `CS_RUNTIME` CodeDirectory and a CMS
/// blob, as a vendor's signature has (`add-agent-adhoc-resign` 3.2), and a
/// `__TEXT` segment.
fn hardened_vendor_macho(host: &HostPlatform) -> Vec<u8> {
    let cputype = match host.arch {
        CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
        CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
    };
    let (code_limit, region) = (4096usize, 4096usize);
    let mut b = vec![0u8; code_limit];
    let le = |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    le(&mut b, 0, 0xFEED_FACF);
    le(&mut b, 4, cputype);
    le(&mut b, 12, 2); // MH_EXECUTE
    le(&mut b, 16, 3); // ncmds
    le(&mut b, 20, 24 + 16 + 72); // sizeofcmds
    le(&mut b, 32, object::macho::LC_BUILD_VERSION);
    le(&mut b, 36, 24);
    le(&mut b, 40, 1); // platform macOS
    le(&mut b, 44, 13 << 16);
    le(&mut b, 48, 13 << 16);
    le(&mut b, 56, 0x1d); // LC_CODE_SIGNATURE
    le(&mut b, 60, 16);
    le(&mut b, 64, code_limit as u32);
    le(&mut b, 68, region as u32);
    le(&mut b, 72, 0x19); // LC_SEGMENT_64 __TEXT over the code
    le(&mut b, 76, 72);
    b[80..86].copy_from_slice(b"__TEXT");
    b[120..128].copy_from_slice(&(code_limit as u64).to_le_bytes()); // filesize
    for (i, byte) in b.iter_mut().enumerate().skip(144) {
        *byte = (i % 241) as u8;
    }
    let be = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
    let ident = b"vendor.agent\0";
    let mut cd = Vec::new();
    let cd_len = 88 + ident.len() + 32;
    for x in [
        0xfade_0c02,
        cd_len as u32,
        0x2_0400,
        0x1_0000, // CS_RUNTIME, no CS_ADHOC: certificate-signed
        (88 + ident.len()) as u32,
        88,
        0,
        1,
        code_limit as u32,
    ] {
        be(&mut cd, x);
    }
    cd.extend_from_slice(&[32, 2, 0, 12]);
    cd.resize(88, 0);
    cd.extend_from_slice(ident);
    cd.extend_from_slice(&[0u8; 32]);
    let cms = 108usize;
    let mut sig = Vec::new();
    for x in [0xfade_0cc0, (28 + cd_len + cms) as u32, 2, 0, 28, 0x1_0000] {
        be(&mut sig, x);
    }
    be(&mut sig, (28 + cd_len) as u32);
    sig.extend_from_slice(&cd);
    be(&mut sig, 0xfade_0b01);
    be(&mut sig, cms as u32);
    sig.resize(sig.len() + cms - 8, 0x5a);
    sig.resize(region, 0);
    b.extend_from_slice(&sig);
    b
}

/// `add-agent-adhoc-resign` 3.2: a declared artifact's Mach-O is re-signed
/// ad-hoc before publishing, reproducibly; a digest mismatch refuses before
/// anything is re-signed; an artifact with no Mach-O fails; an undeclared
/// artifact is published as downloaded. Nothing here runs the binary, so it
/// runs on any host, materializing for a synthetic `macos-arm64` one.
#[test]
fn a_declared_macos_artifact_is_re_signed_ad_hoc_reproducibly_after_verification() {
    let dir = scratch("adhoc");
    let tls = tls_fixture();
    let host = HostPlatform {
        platform_id: "macos-arm64".to_owned(),
        arch: CpuArch::Aarch64,
        os_version: OsVersion::parse("15.0").unwrap(),
        linux_libc: None,
    };
    let vendor = hardened_vendor_macho(&host);
    let agent_tgz = build_single_tar_gz(b"bin/agent", &vendor);
    let script_tgz = build_single_tar_gz(b"bin/agent", b"#!/bin/sh\necho agent\n");
    let (agent_sha, script_sha) = (sha256_hex(&agent_tgz), sha256_hex(&script_tgz));
    let (a, s) = (agent_tgz.clone(), script_tgz.clone());
    let port = spawn_https_server(&tls, move |path| {
        ServerBehavior::Bytes(if path.contains("script") {
            s.clone()
        } else {
            a.clone()
        })
    });
    let opts = MaterializeOptions {
        custom_roots: Some(Arc::clone(&tls.roots)),
        host: Some(host.clone()),
        ..MaterializeOptions::default()
    };
    let recipe = |file: &str, sha: &str, declared: bool| {
        let mut toml = recipe_toml_for_host(
            "resigned-agent",
            "1.0.0",
            &format!("https://127.0.0.1:{port}/{file}"),
            sha,
            &host,
        );
        if declared {
            toml = toml.replace(
                "min_os = \"13.0\"\n",
                "min_os = \"13.0\"\nmacos_signature = \"adhoc\"\n",
            );
            assert!(toml.contains("macos_signature"));
        }
        parse_recipe(&toml, RecipeSource::Embedded)
            .unwrap()
            .resolve(&host.platform_id, None)
            .unwrap()
    };
    let published = |store: &AgentStore| {
        store
            .list_entries()
            .unwrap()
            .into_iter()
            .filter(|e| e.published)
            .count()
    };

    // Re-signed, and the same bytes from two empty stores.
    let mut digests = Vec::new();
    for n in 0..2 {
        let store = AgentStore::open_at(dir.join(format!("store-{n}")));
        let mat = store
            .materialize(recipe("agent.tar.gz", &agent_sha, true), &opts)
            .unwrap();
        let mut bytes = std::fs::read(mat.content_dir.join("bin/agent")).unwrap();
        assert_ne!(bytes, vendor, "the vendor's signature was replaced");
        assert_eq!(bytes.len(), vendor.len(), "never grown");
        let report = devcroft::macho::process(&mut bytes, devcroft::macho::Mode::Check)
            .expect("an ad-hoc signature with no CMS, every page current");
        assert_eq!(report.stale_slots, 0);
        digests.push(std::fs::read_to_string(mat.object_dir.join("complete.sha256")).unwrap());
    }
    assert_eq!(digests[0], digests[1], "reproducible content digest");

    // Undeclared: published as downloaded, under another object id.
    let store = AgentStore::open_at(dir.join("store-plain"));
    let plain = recipe("agent.tar.gz", &agent_sha, false);
    assert_ne!(
        plain.object_id(),
        recipe("agent.tar.gz", &agent_sha, true).object_id()
    );
    let mat = store.materialize(plain, &opts).unwrap();
    assert_eq!(
        std::fs::read(mat.content_dir.join("bin/agent")).unwrap(),
        vendor
    );
    drop(mat);

    // A digest mismatch is refused by the download, before extraction and
    // re-signing; nothing is published.
    let store = AgentStore::open_at(dir.join("store-mismatch"));
    let err = store
        .materialize(recipe("agent.tar.gz", &"0".repeat(64), true), &opts)
        .err()
        .unwrap();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(!err.to_string().contains("re-sign"), "{err}");
    assert_eq!(published(&store), 0);

    // Declared, but nothing to re-sign: refused, nothing published.
    let store = AgentStore::open_at(dir.join("store-script"));
    let err = store
        .materialize(recipe("script.tar.gz", &script_sha, true), &opts)
        .err()
        .unwrap();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("no signable Mach-O"), "{err}");
    assert_eq!(published(&store), 0);
    let _ = std::fs::remove_dir_all(dir);
}

/// A tar entry: `typeflag` `b'0'` for a file with `body`, `b'1'` for a hard
/// link to `link`.
fn tar_entry(name: &[u8], typeflag: u8, body: &[u8], link: &[u8]) -> Vec<u8> {
    tar_entry_mode(name, typeflag, 0o755, body, link)
}

fn tar_entry_mode(name: &[u8], typeflag: u8, mode: u32, body: &[u8], link: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut hdr = [0u8; 512];
    hdr[..name.len()].copy_from_slice(name);
    hdr[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let sz = format!("{:011o}\0", body.len());
    hdr[124..136].copy_from_slice(sz.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[157..157 + link.len()].copy_from_slice(link);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(body);
    out.extend(std::iter::repeat_n(0u8, (512 - body.len() % 512) % 512));
    out
}

fn tar_gz(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut tar: Vec<u8> = entries.concat();
    tar.extend_from_slice(&[0u8; 1024]);
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&tar).unwrap();
    enc.finish().unwrap()
}

fn synthetic_macos_host() -> HostPlatform {
    HostPlatform {
        platform_id: "macos-arm64".to_owned(),
        arch: CpuArch::Aarch64,
        os_version: OsVersion::parse("15.0").unwrap(),
        linux_libc: None,
    }
}

/// `add-agent-adhoc-resign` review: a hard link from a re-signing artifact
/// into a file of an artifact that doesn't re-sign shares its inode, so
/// signing in place would change the other artifact's bytes. It is refused
/// before anything is modified; the same link between two artifacts with
/// the same policy (the control) publishes, the vendor bytes unchanged.
#[test]
fn a_hard_link_across_artifacts_with_different_signing_is_refused() {
    let dir = scratch("adhoc-hardlink");
    let tls = tls_fixture();
    let host = synthetic_macos_host();
    let vendor = hardened_vendor_macho(&host);
    let plain = tar_gz(&[tar_entry(b"lib/vendor", b'0', &vendor, b"")]);
    let linked = tar_gz(&[tar_entry(b"bin/agent", b'1', b"", b"lib/vendor")]);
    let (plain_sha, linked_sha) = (sha256_hex(&plain), sha256_hex(&linked));
    let (p, l) = (plain.clone(), linked.clone());
    let port = spawn_https_server(&tls, move |path| {
        ServerBehavior::Bytes(if path.contains("a-plain") {
            p.clone()
        } else {
            l.clone()
        })
    });
    let opts = MaterializeOptions {
        custom_roots: Some(Arc::clone(&tls.roots)),
        host: Some(host.clone()),
        ..MaterializeOptions::default()
    };
    let recipe = |declared: bool| {
        let base = recipe_toml_for_host(
            "linked-agent",
            "1.0.0",
            &format!("https://127.0.0.1:{port}/a-plain.tar.gz"),
            &plain_sha,
            &host,
        );
        let second = format!(
            "[[platforms.{plat}.artifacts]]\nurl = \"https://127.0.0.1:{port}/b-linked.tar.gz\"\n\
             sha256 = \"sha256:{linked_sha}\"\nlayout = \"archive\"\narchive_format = \"tar.gz\"\n\
             arch = \"aarch64\"\nmin_os = \"13.0\"\n{sig}",
            plat = host.platform_id,
            sig = if declared {
                "macos_signature = \"adhoc\"\n"
            } else {
                ""
            },
        );
        parse_recipe(&format!("{base}\n{second}"), RecipeSource::Embedded)
            .unwrap()
            .resolve(&host.platform_id, None)
            .unwrap()
    };

    let store = AgentStore::open_at(dir.join("store-mixed"));
    let err = store.materialize(recipe(true), &opts).err().unwrap();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("hard link"), "{err}");
    assert!(
        store.list_entries().unwrap().iter().all(|e| !e.published),
        "nothing published"
    );

    let store = AgentStore::open_at(dir.join("store-same"));
    let mat = store.materialize(recipe(false), &opts).unwrap();
    assert_eq!(
        std::fs::read(mat.content_dir.join("lib/vendor")).unwrap(),
        vendor
    );
    drop(mat);
    let _ = std::fs::remove_dir_all(dir);
}

/// The receipt covers every mode, so it must not depend on the `umask` of
/// the process that materialized the object. Runs the materialization in
/// two child processes of this test binary, under `022` and `077`, and
/// compares their receipts.
#[test]
fn the_receipt_does_not_depend_on_the_umask() {
    let exe = std::env::current_exe().unwrap();
    let digest = |mask: &str| {
        let out = Command::new(&exe)
            .args([
                "--exact",
                "umask_child_materializes_a_re_signed_object",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("DEVCROFT_TEST_UMASK", mask)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
            .lines()
            .find_map(|l| l.split_once("RECEIPT=").map(|(_, d)| d.trim()))
            .unwrap_or_else(|| panic!("no receipt in {stdout}"))
            .to_owned()
    };
    assert_eq!(digest("022"), digest("077"));
}

/// The child half of [`the_receipt_does_not_depend_on_the_umask`]; does
/// nothing unless that test runs it.
#[test]
fn umask_child_materializes_a_re_signed_object() {
    let Ok(mask) = std::env::var("DEVCROFT_TEST_UMASK") else {
        return;
    };
    let mask = libc::mode_t::from_str_radix(&mask, 8).unwrap();
    // SAFETY: `umask` only sets the process's file-creation mask; this test
    // runs alone in its own child process (`--test-threads=1`, `--exact`).
    unsafe {
        libc::umask(mask);
    }
    let dir = scratch(&format!("adhoc-umask-{mask:o}"));
    let tls = tls_fixture();
    let host = synthetic_macos_host();
    let tgz = build_single_tar_gz(b"bin/agent", &hardened_vendor_macho(&host));
    let sha = sha256_hex(&tgz);
    let port = spawn_https_server(&tls, move |_| ServerBehavior::Bytes(tgz.clone()));
    let toml = recipe_toml_for_host(
        "resigned-agent",
        "1.0.0",
        &format!("https://127.0.0.1:{port}/agent.tar.gz"),
        &sha,
        &host,
    )
    .replace(
        "min_os = \"13.0\"\n",
        "min_os = \"13.0\"\nmacos_signature = \"adhoc\"\n",
    );
    let resolved = parse_recipe(&toml, RecipeSource::Embedded)
        .unwrap()
        .resolve(&host.platform_id, None)
        .unwrap();
    let store = AgentStore::open_at(dir.join("store"));
    let opts = MaterializeOptions {
        custom_roots: Some(Arc::clone(&tls.roots)),
        host: Some(host),
        ..MaterializeOptions::default()
    };
    let mat = store.materialize(resolved, &opts).unwrap();
    let receipt = std::fs::read_to_string(mat.object_dir.join("complete.sha256")).unwrap();
    println!("RECEIPT={}", receipt.trim());
    drop(mat);
    let _ = std::fs::remove_dir_all(dir);
}

fn npm_sha512_integrity(bytes: &[u8]) -> String {
    use base64::Engine as _;
    use sha2::Sha512;
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
    )
}

/// A recipe whose host artifact is `bin/agent` plus an `npm-lock` adapter
/// tree under `adapter`, served from `registry`; `served` maps each tarball
/// path to its bytes and `integrity` overrides what the lock records.
fn npm_lock_recipe(
    host: &HostPlatform,
    port: u16,
    agent_tgz: &[u8],
    packages: &[(&str, &str, &[u8], &str)],
) -> String {
    let base = recipe_toml_for_host(
        "npm-agent",
        "1.0.0",
        &format!("https://127.0.0.1:{port}/agent.tar.gz"),
        &sha256_hex(agent_tgz),
        host,
    );
    let (min_os, libc_line) = match host.linux_libc {
        None => ("13.0", String::new()),
        Some(LinuxLibc::Gnu) => ("0.0", "libc = \"gnu\"\n".to_string()),
        Some(LinuxLibc::Musl) => ("0.0", "libc = \"musl\"\n".to_string()),
        Some(LinuxLibc::Static) => ("0.0", "libc = \"static\"\n".to_string()),
    };
    let plat = &host.platform_id;
    let mut out = format!(
        "{base}\n[[platforms.{plat}.artifacts]]\nurl = \"https://127.0.0.1:{port}/registry/\"\n\
         layout = \"npm-lock\"\ndest = \"adapter\"\narch = \"{}\"\nmin_os = \"{min_os}\"\n{libc_line}\n",
        host.arch.as_str()
    );
    for (path, tarball, bytes, extra) in packages {
        out.push_str(&format!(
            "[[platforms.{plat}.artifacts.packages]]\npath = \"{path}\"\n\
             resolved = \"https://127.0.0.1:{port}/registry/{tarball}\"\n\
             integrity = \"{}\"\n{extra}\n",
            npm_sha512_integrity(bytes)
        ));
    }
    out
}

/// `add-claude-agent-recipe` task 1.2: an `npm-lock` artifact installs the
/// lockfile's tree for this platform from its registry, every tarball
/// checked against its SHA-512 integrity, links the top-level commands, and
/// a tarball whose bytes differ from the lock publishes nothing.
#[test]
fn an_npm_lock_artifact_installs_the_locked_tree_and_refuses_a_changed_tarball() {
    let dir = scratch("npm-lock");
    let tls = tls_fixture();
    let host = HostPlatform::current().unwrap();
    let agent_tgz = tar_gz(&[tar_entry(
        b"bin/agent",
        b'0',
        &host_compatible_executable_bytes(&host),
        b"",
    )]);
    let adapter = tar_gz(&[
        tar_entry_mode(b"package/package.json", b'0', 0o644, b"{}", b""),
        tar_entry_mode(
            b"package/dist/index.js",
            b'0',
            0o644,
            b"console.log(1)\n",
            b"",
        ),
    ]);
    let dep = tar_gz(&[tar_entry_mode(
        b"package/index.js",
        b'0',
        0o644,
        b"1\n",
        b"",
    )]);
    let foreign = b"never fetched".to_vec();

    let served: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let tampered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let port = {
        let (served, tampered) = (Arc::clone(&served), Arc::clone(&tampered));
        let (agent_tgz, adapter, dep) = (agent_tgz.clone(), adapter.clone(), dep.clone());
        spawn_https_server(&tls, move |path| {
            served.lock().unwrap().push(path.to_string());
            ServerBehavior::Bytes(match path {
                "/agent.tar.gz" => agent_tgz.clone(),
                "/registry/@scope/adapter/-/adapter-1.0.0.tgz" => adapter.clone(),
                "/registry/dep/-/dep-2.0.0.tgz"
                    if tampered.load(std::sync::atomic::Ordering::SeqCst) =>
                {
                    tar_gz(&[tar_entry(b"package/index.js", b'0', b"changed\n", b"")])
                }
                "/registry/dep/-/dep-2.0.0.tgz" => dep.clone(),
                _ => b"not found".to_vec(),
            })
        })
    };
    let packages: [(&str, &str, &[u8], &str); 3] = [
        (
            "node_modules/@scope/adapter",
            "@scope/adapter/-/adapter-1.0.0.tgz",
            &adapter,
            "bin = { scope-adapter = \"dist/index.js\" }",
        ),
        (
            "node_modules/@scope/adapter/node_modules/dep",
            "dep/-/dep-2.0.0.tgz",
            &dep,
            "",
        ),
        (
            "node_modules/foreign",
            "foreign/-/foreign-1.0.0.tgz",
            &foreign,
            "optional = true\nos = [\"win32\"]",
        ),
    ];
    let toml = npm_lock_recipe(&host, port, &agent_tgz, &packages);
    let resolved = parse_recipe(&toml, RecipeSource::Embedded)
        .unwrap()
        .resolve(&host.platform_id, None)
        .unwrap();
    let opts = MaterializeOptions {
        custom_roots: Some(Arc::clone(&tls.roots)),
        host: Some(host.clone()),
        ..MaterializeOptions::default()
    };

    // A changed tarball fails its integrity and publishes nothing.
    tampered.store(true, std::sync::atomic::Ordering::SeqCst);
    let store = AgentStore::open_at(dir.join("store"));
    let err = store.materialize(resolved.clone(), &opts).err().unwrap();
    assert_eq!(err.layer(), "provider", "{err}");
    assert!(err.to_string().contains("expected sha512:"), "{err}");
    assert!(store.list_entries().unwrap().is_empty());

    tampered.store(false, std::sync::atomic::Ordering::SeqCst);
    served.lock().unwrap().clear();
    let mat = store.materialize(resolved, &opts).unwrap();
    let root = mat.content_dir.join("adapter/node_modules");
    assert_eq!(
        std::fs::read(root.join("@scope/adapter/package.json")).unwrap(),
        b"{}"
    );
    assert_eq!(
        std::fs::read(root.join("@scope/adapter/node_modules/dep/index.js")).unwrap(),
        b"1\n"
    );
    // The command is linked as npm links it, and its target is executable.
    let link = root.join(".bin/scope-adapter");
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        PathBuf::from("../@scope/adapter/dist/index.js")
    );
    let mode = std::fs::metadata(&link).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0o111, "{mode:o}");
    // The other platform's optional package is never fetched.
    let fetched = served.lock().unwrap().clone();
    assert!(
        !fetched.iter().any(|p| p.contains("foreign")),
        "{fetched:?}"
    );
    assert_eq!(fetched.len(), 3, "{fetched:?}");
    drop(mat);
    let _ = std::fs::remove_dir_all(dir);
}
