//! The mise provider, end to end (`add-mise-provider` tasks 6.2–6.4), driven
//! through the real binary against `samples/mise-sample`.
//!
//! Skips unless the host is a qualified runtime target (native ARM64, glibc
//! on Linux), the process tier is enforceable, and the `mise` on `PATH` is at
//! least the qualified release. The guard is on that capability, not on the
//! binary: an older mise is refused by the provider, so a test that ran
//! against it would measure the refusal rather than the provider.
//!
//! One test drives the whole sequence, because every step shares the real
//! artifact store under `~/.local/share/devcroft-artifacts/mise`, and the
//! steps that remove objects must not interleave with the steps that read
//! them. The first `up` downloads the locked Go archive from dl.google.com.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const QUALIFIED: (u32, u32, u32) = (2026, 11, 9);

fn devcroft(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .args(args)
        .current_dir(dir)
        .env("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"))
        .output()
        .expect("running devcroft")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn qualified_host() -> Option<&'static str> {
    let variant = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-arm64",
        ("linux", "aarch64") if cfg!(target_env = "gnu") => "",
        _ => {
            eprintln!("skipping: mise runtime is qualified only on native ARM64");
            return None;
        }
    };
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: the process-tier backend is not enforceable on this host");
        return None;
    }
    let version = Command::new("mise")
        .arg("--version")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::temp_dir())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let parsed = version.as_deref().and_then(|v| {
        let mut parts = v.split_whitespace().next()?.split('.');
        Some((
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
        ))
    });
    match parsed {
        Some(v) if v >= QUALIFIED => Some(variant),
        _ => {
            eprintln!("skipping: mise >= 2026.11.9 is not on PATH (found {version:?})");
            None
        }
    }
}

struct Project(PathBuf);
impl Drop for Project {
    fn drop(&mut self) {
        let _ = devcroft(&self.0, &["rm", "--yes"]);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn project(variant: &str, name: &str) -> Project {
    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("samples/mise-sample")
        .join(variant);
    let dir = std::env::temp_dir().join(format!("devcroft-mise-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // `{{config_root}}` renders the canonical root (`/private/var` on macOS).
    let dir = dir.canonicalize().unwrap();
    for file in ["mise.toml", "mise.lock", "go.mod", "main.go"] {
        std::fs::copy(sample.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"mise\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&dir).unwrap().sha256;
    let trust = devcroft(&dir, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    Project(dir)
}

fn up(p: &Project) {
    let o = devcroft(&p.0, &["up"]);
    assert!(o.status.success(), "up failed: {}", text(&o));
    assert!(text(&o).contains("guarantee: artifact"), "{}", text(&o));
}

fn sh(p: &Project, script: &str) -> Output {
    devcroft(&p.0, &["exec", "--", "sh", "-c", script])
}

/// The installed `go`, and the object id it lives in.
fn installed_go(p: &Project) -> (String, String) {
    let o = sh(p, "command -v go");
    assert!(o.status.success(), "{}", text(&o));
    let go = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    let id = go
        .split("/devcroft-artifacts/mise/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("go is not in the artifact store: {go}"))
        .to_owned();
    (go, id)
}

fn store() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap()).join(".local/share/devcroft-artifacts/mise")
}

#[test]
fn locked_restore_runtime_boundaries_sharing_and_reclamation() {
    let Some(variant) = qualified_host() else {
        return;
    };
    let pid = std::process::id();
    let a = project(variant, &format!("misea{pid}"));
    let lock_before = std::fs::read(a.0.join("mise.lock")).unwrap();

    // 6.2 cold (or warm) locked restore; inputs unchanged.
    up(&a);
    assert_eq!(std::fs::read(a.0.join("mise.lock")).unwrap(), lock_before);
    let o = devcroft(
        &a.0,
        &[
            "exec",
            "--",
            "go",
            "build",
            "-buildvcs=false",
            "-o",
            "hello",
            ".",
        ],
    );
    assert!(o.status.success(), "build: {}", text(&o));
    let o = devcroft(&a.0, &["exec", "--", "./hello"]);
    assert!(
        text(&o).contains("built with locked mise Go"),
        "{}",
        text(&o)
    );

    // 6.4 `[env]` ran confined, anchored at the project.
    let o = sh(&a, "echo \"$CGO_ENABLED|$GOCACHE\"");
    let root = a.0.display().to_string();
    assert_eq!(text(&o).trim(), format!("0|{root}/.cache/go"));

    // 6.3 the installation is read-only and the host toolchain is absent.
    let (go, id) = installed_go(&a);
    let o = sh(&a, &format!("echo x >> '{go}'"));
    assert!(!o.status.success(), "a write to {go} succeeded");
    for tool in ["cc", "gcc", "ld", "git"] {
        let o = sh(&a, &format!("command -v {tool}"));
        assert!(!o.status.success(), "{tool} resolves: {}", text(&o));
        let o = sh(&a, &format!("/usr/bin/{tool} --version"));
        assert!(!o.status.success(), "/usr/bin/{tool} ran: {}", text(&o));
    }
    let render = text(&devcroft(&a.0, &["policy", "--render"]));
    assert!(render.contains("provider:mise"), "{render}");
    // `add-confined-materialization` 2.1: the object was installed confined,
    // and the policy it ran under is recorded with it and rendered: the
    // lock's one host, and nothing left beside the object.
    assert!(store().join(&id).join("materialization.json").is_file());
    let section = render
        .split("\nmaterialization: (mise's installer")
        .nth(1)
        .unwrap_or_else(|| panic!("no materialization section: {render}"));
    assert!(
        section
            .lines()
            .any(|l| l.contains("dl.google.com") && l.trim_end().ends_with("materialization:mise")),
        "{section}"
    );
    assert!(render.contains("resolution: at `up`, confined"), "{render}");
    for leftover in [format!(".{id}.tmp"), format!(".{id}.runtime")] {
        assert!(!store().join(&leftover).exists(), "{leftover} was left");
    }
    // `env` by path is `env` by name, the runtime's, never the host's.
    {
        for env in ["env", "/usr/bin/env"] {
            let o = sh(&a, &format!("{env} --version"));
            assert!(text(&o).contains("uutils"), "{env}: {}", text(&o));
        }
        assert!(!render.contains("host:/usr/bin/env"), "{render}");
    }
    for line in render.lines() {
        assert!(
            !line.trim_start().starts_with("/usr/bin ") && line.trim() != "/usr/bin",
            "/usr/bin is granted: {line}"
        );
    }
    // `embed-brush-runtime` slice A: the fixture installs no shell, so `sh` is
    // the runtime's by name and by path, and nothing of the host's is granted.
    let path = text(&sh(&a, "printf %s \"$PATH\""));
    assert!(
        !path.split(':').any(|d| d == "/usr/bin" || d == "/bin"),
        "a host directory is on PATH: {path}"
    );
    for lookup in ["sh (by name)", "/bin/sh"] {
        let line = render
            .lines()
            .find(|l| l.trim_start().starts_with(lookup))
            .unwrap_or_default();
        assert!(
            line.contains(&format!("runtime:gen-{}:", devcroft::runtime::GENERATION)),
            "{lookup}: {render}"
        );
    }
    assert!(
        !render.contains("host:") && render.contains(" host 0,"),
        "{render}"
    );
    for line in render.lines().map(str::trim_start) {
        assert!(
            !["/bin ", "/var/select ", "/usr/bin/env  ", "/usr/bin/dash "]
                .iter()
                .any(|g| line.starts_with(g) && !line.contains("runtime:")),
            "a host shell path is granted: {line}"
        );
    }
    assert!(
        text(&devcroft(&a.0, &["status"])).contains("shell: this environment has no shell"),
        "the runtime shell is not stated"
    );
    let o = sh(
        &a,
        "printf '#!/bin/sh\\necho shebang $0\\n' > s.sh; chmod +x s.sh; ./s.sh",
    );
    assert!(text(&o).contains("shebang ./s.sh"), "{}", text(&o));
    let o = sh(
        &a,
        "printf '#!/bin/bash\\necho ran\\n' > b.sh; chmod +x b.sh; ./b.sh",
    );
    assert!(!text(&o).contains("ran\n"), "bash ran: {}", text(&o));
    // A program Go starts reaches `/bin/sh` too (GOFLAGS, macOS).
    std::fs::write(
        a.0.join("exec_test.go"),
        "package main\nimport (\"os/exec\"; \"testing\")\n\
         func TestSh(t *testing.T) { for _, c := range [][]string{{\"/bin/sh\", \"-c\", \"true\"}, \
         {\"./s.sh\"}, {\"/usr/bin/env\", \"true\"}} { if o, e := exec.Command(c[0], c[1:]...).CombinedOutput(); \
         e != nil { t.Fatal(c, string(o), e) } } }\n",
    )
    .unwrap();
    let o = sh(&a, "go test -buildvcs=false .");
    assert!(o.status.success(), "{}", text(&o));
    for f in ["exec_test.go", "s.sh", "b.sh"] {
        std::fs::remove_file(a.0.join(f)).unwrap();
    }

    // 6.4 staleness: a newly consumed dotenv, then its removal.
    let manifest = std::fs::read_to_string(a.0.join("mise.toml")).unwrap();
    std::fs::write(a.0.join(".env.extra"), "EXTRA=1\n").unwrap();
    std::fs::write(
        a.0.join("mise.toml"),
        manifest.replace("[env]\n", "[env]\n_.file = \".env.extra\"\n"),
    )
    .unwrap();
    let status = text(&devcroft(&a.0, &["status"]));
    assert!(status.contains("env: stale"), "{status}");
    std::fs::write(a.0.join("mise.toml"), &manifest).unwrap();
    std::fs::remove_file(a.0.join(".env.extra")).unwrap();
    let status = text(&devcroft(&a.0, &["status"]));
    assert!(status.contains("env: fresh"), "{status}");

    // 6.2 two consumers of one object; the first `rm` keeps it.
    let b = project(variant, &format!("miseb{pid}"));
    up(&b);
    assert_eq!(installed_go(&b).1, id, "same recipe, different object");
    let o = devcroft(&a.0, &["rm", "--yes"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(store().join(&id).join("complete.sha256").is_file());
    let o = devcroft(&b.0, &["exec", "--", "go", "version"]);
    assert!(text(&o).contains("go1.24.0"), "{}", text(&o));

    // The last `rm` removes it, with its lock file.
    let o = devcroft(&b.0, &["rm", "--yes"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        !store().join(&id).exists(),
        "object {id} survived its last reference"
    );
    assert!(!store().join(format!(".{id}.lock")).exists());

    // 6.2 an interrupted installation (no completion record) is removed
    // under the object lock and installed again.
    let half = store().join(&id).join("data/installs/http-go/1.24.0/bin");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("go"), "#!/bin/sh\necho forged\n").unwrap();
    up(&a);
    let o = devcroft(&a.0, &["exec", "--", "go", "version"]);
    assert!(text(&o).contains("go1.24.0"), "{}", text(&o));
}

#[test]
fn a_write_grant_over_the_artifact_store_is_refused_at_config() {
    let Some(_) = qualified_host() else {
        return;
    };
    let overlap_root = PathBuf::from(std::env::var("HOME").unwrap())
        .join(".local/share/devcroft-artifacts")
        .join(format!("overlap-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&overlap_root);
    std::fs::create_dir_all(&overlap_root).unwrap();
    let _guard = Project(overlap_root.clone());
    std::fs::write(
        overlap_root.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"misew{}\"\n[env]\nprovider = \"mise\"\n\
             [network]\ndefault = \"deny\"\n",
            std::process::id(),
        ),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&overlap_root)
        .unwrap()
        .sha256;
    let trust = devcroft(&overlap_root, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    let o = devcroft(&overlap_root, &["up"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("config:"), "{}", text(&o));
    assert!(text(&o).contains("devcroft-artifacts"), "{}", text(&o));
}

/// `add-confined-materialization` 2.2: a core runtime (`go = "1.24"`) and a
/// bare registry name (`jq`, resolved by the lock to `aqua:`) are
/// materialized confined, and each runs inside at its locked version.
#[test]
fn core_and_registry_tools_materialize_confined() {
    if qualified_host().is_none() {
        return;
    }
    let name = format!("misecore{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-mise-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mise-core");
    for file in ["mise.toml", "mise.lock"] {
        std::fs::copy(fixture.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"mise\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let p = Project(dir);
    let sha = devcroft::config::load_verified_at(&p.0).unwrap().sha256;
    let trust = devcroft(&p.0, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    up(&p);
    let o = devcroft(&p.0, &["exec", "--", "go", "version"]);
    assert!(text(&o).contains("go1.24.13"), "{}", text(&o));
    let o = devcroft(&p.0, &["exec", "--", "jq", "--version"]);
    assert_eq!(text(&o).trim(), "jq-1.7.1", "{}", text(&o));
    let render = text(&devcroft(&p.0, &["policy", "--render"]));
    let section = render
        .split("\nmaterialization: (mise's installer")
        .nth(1)
        .unwrap_or_else(|| panic!("no materialization section: {render}"));
    for (host, origin) in [
        ("dl.google.com", "materialization:mise"),
        ("github.com", "materialization:mise"),
        (
            "release-assets.githubusercontent.com",
            "materialization:mise:aqua",
        ),
    ] {
        assert!(
            section
                .lines()
                .any(|l| l.trim_start().starts_with(host) && l.trim_end().ends_with(origin)),
            "{host} {origin}: {section}"
        );
    }
}

/// `add-confined-materialization` 2.3: a tool's `postinstall` runs inside
/// the materialization boundary. Its write into the tool's install
/// directory lands in the object; its write into the caller's home is
/// refused, and no marker appears there.
#[test]
fn a_postinstall_runs_confined() {
    if qualified_host().is_none() {
        return;
    }
    let name = format!("misepost{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-mise-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mise-core");
    std::fs::copy(fixture.join("mise.lock"), dir.join("mise.lock")).unwrap();
    let sentinel = PathBuf::from(std::env::var("HOME").unwrap()).join(format!(
        ".devcroft-postinstall-sentinel-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&sentinel);
    std::fs::write(
        dir.join("mise.toml"),
        format!(
            "[tools]\ngo = \"1.24\"\njq = {{ version = \"1.7.1\", postinstall = \
             \"touch '{}' 2>/dev/null || true; echo ran > \\\"$MISE_TOOL_INSTALL_PATH/postinstall-ran\\\"\" }}\n",
            sentinel.display()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"mise\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let p = Project(dir);
    let sha = devcroft::config::load_verified_at(&p.0).unwrap().sha256;
    let trust = devcroft(&p.0, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    up(&p);
    assert!(
        !sentinel.exists(),
        "the postinstall wrote the caller's home"
    );
    let o = devcroft(&p.0, &["exec", "--", "sh", "-c", "command -v jq"]);
    let jq = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    let id = jq
        .split("/devcroft-artifacts/mise/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("jq is not in the store: {}", text(&o)))
        .to_owned();
    let installs = store().join(id).join("data/installs/jq/1.7.1");
    assert_eq!(
        std::fs::read_to_string(installs.join("postinstall-ran"))
            .ok()
            .as_deref(),
        Some("ran\n"),
        "the postinstall did not run in the object"
    );
}

/// `add-confined-materialization` 2.4: `status` and `policy --render` show
/// how the lock pins each tool. Both fixture tools are pinned by URL and
/// checksum, so `up` prints no version-only warning.
#[test]
fn pin_levels_are_shown_per_tool() {
    if qualified_host().is_none() {
        return;
    }
    let name = format!("misepin{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-mise-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mise-core");
    for file in ["mise.toml", "mise.lock"] {
        std::fs::copy(fixture.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"mise\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let p = Project(dir);
    let sha = devcroft::config::load_verified_at(&p.0).unwrap().sha256;
    let trust = devcroft(&p.0, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    let o = devcroft(&p.0, &["up"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!text(&o).contains("pinned by version only"), "{}", text(&o));
    let status = text(&devcroft(&p.0, &["status"]));
    for tool in ["go", "jq"] {
        assert!(
            status.contains(&format!("mise tool {tool}: pin: bytes")),
            "{status}"
        );
    }
    let render = text(&devcroft(&p.0, &["policy", "--render"]));
    let pins = render
        .split("materialization.pins:")
        .nth(1)
        .unwrap_or_else(|| panic!("no pins: {render}"));
    assert!(pins.contains("mise tool go: pin: bytes"), "{pins}");
}

/// `add-confined-materialization` 2.5: `doctor` on a mise project names
/// no host shell, and says `mise run` is unavailable inside.
#[test]
fn doctor_names_no_host_shell() {
    if qualified_host().is_none() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("devcroft-mise-e2e-doctor{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mise-core");
    for file in ["mise.toml", "mise.lock"] {
        std::fs::copy(fixture.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        "[sandbox]\nname = \"misedoctor\"\n[env]\nprovider = \"mise\"\n",
    )
    .unwrap();
    let out = text(&devcroft(&dir, &["doctor"]));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.contains("never the host's"), "{out}");
    assert!(
        out.contains("`mise run` is unavailable inside the sandbox"),
        "{out}"
    );
    for host_shell in ["/bin/bash", "/bin/dash", "/bin/sh;"] {
        assert!(!out.contains(&format!("shell {host_shell}")), "{out}");
    }
}

/// `add-confined-materialization` 5.4: `node = "24"` through core mise
/// installs confined, and both `node` and `npm` run in the sandbox. mise's
/// own `npm` wrapper is a `bash` script, which a session can't run, so the
/// installer turns it off and `npm` is node's own.
#[test]
fn core_node_installs_confined_and_npm_runs() {
    if qualified_host().is_none() {
        return;
    }
    let name = format!("misenode{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-mise-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mise-node");
    for file in ["mise.toml", "mise.lock"] {
        std::fs::copy(fixture.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"mise\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let p = Project(dir);
    let sha = devcroft::config::load_verified_at(&p.0).unwrap().sha256;
    let trust = devcroft(&p.0, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    up(&p);
    let o = devcroft(&p.0, &["exec", "--", "node", "--version"]);
    assert_eq!(text(&o).trim(), "v24.23.0", "{}", text(&o));
    let o = devcroft(&p.0, &["exec", "--", "npm", "--version"]);
    assert!(o.status.success(), "npm: {}", text(&o));
}

/// `add-confined-materialization` 2.6, measured: mise sends no credential
/// header on a download, so a broker's endpoint refuses its requests (401),
/// and a CONNECT tunnel would carry no credential. A lock that reaches a
/// brokered host is refused at layer `provider`, naming the broker and the
/// host, before anything is installed.
#[test]
fn a_brokered_host_is_refused_for_mise_by_name() {
    let Some(variant) = qualified_host() else {
        return;
    };
    let pid = std::process::id();
    let config = std::env::temp_dir().join(format!("devcroft-mise-broker-config-{pid}"));
    std::fs::create_dir_all(config.join("devcroft")).unwrap();
    std::fs::write(
        config.join("devcroft/config.toml"),
        "[[credentials.broker]]\nhost = \"dl.google.com\"\nheader = \"x-devcroft-broker-test\"\n\
         env = \"MATERIALIZE_BROKER_TEST_KEY\"\nendpoint_env = \"MATERIALIZE_BROKER_TEST_URL\"\n",
    )
    .unwrap();
    let run = |p: &Project, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_devcroft"))
            .args(args)
            .current_dir(&p.0)
            .env("DEVCROFT_KEEPER_EXE", env!("CARGO_BIN_EXE_devcroft"))
            .env("XDG_CONFIG_HOME", &config)
            .env("MATERIALIZE_BROKER_TEST_KEY", "not-a-secret")
            .output()
            .unwrap()
    };
    let brokered = |name: &str, lock: &dyn Fn(String) -> String| {
        let p = project(variant, name);
        // A lock no other test has, so this installs rather than reusing an
        // object; and the host in the session's allowlist, which a broker
        // requires.
        let text = std::fs::read_to_string(p.0.join("mise.lock")).unwrap();
        std::fs::write(
            p.0.join("mise.lock"),
            lock(format!("{text}# broker {name}\n")),
        )
        .unwrap();
        let manifest = std::fs::read_to_string(p.0.join("devcroft.toml")).unwrap();
        std::fs::write(
            p.0.join("devcroft.toml"),
            manifest.replace(
                "default = \"deny\"\n",
                "default = \"deny\"\nallow = [\"dl.google.com\"]\n",
            ),
        )
        .unwrap();
        let sha = devcroft::config::load_verified_at(&p.0).unwrap().sha256;
        let trust = run(&p, &["trust", "--yes", "--sha256", &sha]);
        assert!(trust.status.success(), "trust failed: {trust:?}");
        p
    };

    let p = brokered(&format!("misebroker{pid}"), &|l| l);
    let o = run(&p, &["up"]);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    for needle in [
        "credentials.broker (`MATERIALIZE_BROKER_TEST_KEY`)",
        "`dl.google.com`",
        "mise sends no credential header",
    ] {
        assert!(text(&o).contains(needle), "{needle}: {}", text(&o));
    }
    assert!(
        !text(&run(&p, &["logs"])).contains("[materialize mise]"),
        "the installer ran"
    );
    let _ = run(&p, &["rm", "--yes"]);
    let _ = std::fs::remove_dir_all(&config);
}
