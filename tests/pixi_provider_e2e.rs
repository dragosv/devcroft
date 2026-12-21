//! The pixi provider, end to end (`add-pixi-provider` group 5), driven
//! through the real binary against `samples/pixi-sample`.
//!
//! Skips unless the host is a qualified runtime target (native ARM64, glibc
//! on Linux), the process tier is enforceable, and the `pixi` on `PATH` is at
//! least the qualified release: an older pixi is refused by the provider, so
//! running against it would measure the refusal rather than the provider.
//!
//! One test drives the sequence that shares the real artifact store under
//! `~/.local/share/devcroft-artifacts/pixi`, because the steps that remove
//! objects must not interleave with the steps that read them. The first
//! `up` downloads the locked conda-forge packages.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const QUALIFIED: (u32, u32, u32) = (0, 84, 2);

/// Every test here shares the real artifact store, and a sandbox one test
/// brings up can reference the object another test expects its last `rm` to
/// remove (same recipe, same object, measured on Linux). They run one at a
/// time.
static STORE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serialized() -> std::sync::MutexGuard<'static, ()> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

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

fn qualified_host() -> bool {
    let native = matches!(
        (std::env::consts::OS, std::env::consts::ARCH),
        ("macos", "aarch64")
    ) || (std::env::consts::OS == "linux"
        && std::env::consts::ARCH == "aarch64"
        && cfg!(target_env = "gnu"));
    if !native {
        eprintln!("skipping: pixi runtime is qualified only on native ARM64");
        return false;
    }
    if !devcroft::policy::backend_supported() {
        eprintln!("skipping: the process-tier backend is not enforceable on this host");
        return false;
    }
    let version = Command::new("pixi")
        .arg("--version")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::temp_dir())
        .env("PIXI_NO_CONFIG", "true")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    let parsed = version.as_deref().and_then(|v| {
        let word = v.split_whitespace().nth(1)?;
        let mut parts = word.split('.');
        Some((
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
        ))
    });
    match parsed {
        Some(v) if v >= QUALIFIED => true,
        _ => {
            eprintln!("skipping: pixi >= 0.84.2 is not on PATH (found {version:?})");
            false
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

fn project(name: &str, devcroft_toml_extra: &str) -> Project {
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/pixi-sample");
    let dir = std::env::temp_dir().join(format!("devcroft-pixi-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    let dir = dir.canonicalize().unwrap();
    for file in ["pixi.toml", "pixi.lock", "check.py", "scripts/activate.sh"] {
        std::fs::copy(sample.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"pixi\"\n\
             [network]\ndefault = \"deny\"\n{devcroft_toml_extra}"
        ),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&dir).unwrap().sha256;
    let trust = devcroft(&dir, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    Project(dir)
}

fn up(p: &Project) -> String {
    let o = devcroft(&p.0, &["up"]);
    assert!(o.status.success(), "up failed: {}", text(&o));
    assert!(text(&o).contains("guarantee: artifact"), "{}", text(&o));
    text(&o)
}

fn sh(p: &Project, script: &str) -> Output {
    devcroft(&p.0, &["exec", "--", "sh", "-c", script])
}

/// The environment's `python`, and the object id it lives in.
fn installed_python(p: &Project) -> (String, String) {
    let o = sh(p, "command -v python");
    assert!(o.status.success(), "{}", text(&o));
    let python = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    let id = python
        .split("/devcroft-artifacts/pixi/")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("python is not in the artifact store: {python}"))
        .to_owned();
    (python, id)
}

fn store() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap()).join(".local/share/devcroft-artifacts/pixi")
}

/// The record's line for one lookup.
fn entry<'a>(render: &'a str, lookup: &str) -> &'a str {
    render
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("{lookup} ")))
        .unwrap_or_default()
}

/// `text` as an executable file, run by name from the project.
fn script(p: &Project, text: &str) -> Output {
    use std::os::unix::fs::PermissionsExt;
    let file = p.0.join("shebang-probe");
    std::fs::write(&file, text).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = devcroft(&p.0, &["exec", "--", "./shebang-probe"]);
    std::fs::remove_file(&file).unwrap();
    o
}

/// `embed-brush-runtime` 2.5: an environment with a `bash` of its own keeps
/// it, as `sh` too, by name and by path.
#[test]
fn an_environment_with_bash_has_that_bash_as_its_shell() {
    let _store = serialized();
    if !qualified_host() {
        return;
    }
    let name = format!("pixish{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-pixi-e2e-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pixi-bash");
    for file in ["pixi.toml", "pixi.lock"] {
        std::fs::copy(fixture.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"pixi\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&dir).unwrap().sha256;
    let trust = devcroft(&dir, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "{}", text(&trust));
    let p = Project(dir);
    let up = up(&p);
    assert!(!up.contains("no shell"), "{up}");
    let render = text(&devcroft(&p.0, &["policy", "--render"]));
    for lookup in ["sh (by name)", "/bin/sh"] {
        let line = entry(&render, lookup);
        assert!(line.contains("provider:pixi:"), "{lookup}: {render}");
    }
    assert!(render.contains(" host 0,"), "{render}");
    for command in ["sh", "/bin/sh"] {
        let o = devcroft(
            &p.0,
            &[
                "exec",
                "--",
                "sh",
                "-c",
                &format!("{command} -c 'echo $BASH_VERSION'"),
            ],
        );
        assert!(text(&o).starts_with("5."), "{command}: {}", text(&o));
    }
    for shebang in ["#!/bin/sh", "#!/usr/bin/env bash"] {
        let o = script(&p, &format!("{shebang}\necho v$BASH_VERSION\n"));
        assert!(text(&o).starts_with("v5."), "{shebang}: {}", text(&o));
    }
    // `/bin/bash` is no base name: nothing is there, and nothing answers.
    let o = script(&p, "#!/bin/bash\necho ran-bash\n");
    assert!(!text(&o).contains("ran-bash"), "{}", text(&o));
}

#[test]
fn locked_restore_activation_boundaries_sharing_and_reclamation() {
    let _store = serialized();
    if !qualified_host() {
        return;
    }
    let pid = std::process::id();
    let a = project(&format!("pixia{pid}"), "");
    let lock_before = std::fs::read(a.0.join("pixi.lock")).unwrap();

    // 5.2 cold (or warm) locked restore; inputs unchanged; nothing written
    // into the project's own `.pixi`.
    up(&a);
    assert_eq!(std::fs::read(a.0.join("pixi.lock")).unwrap(), lock_before);
    assert!(!a.0.join(".pixi").exists(), "up wrote the project's .pixi");
    let o = devcroft(&a.0, &["exec", "--", "python", "check.py"]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("numpy") && out.contains("sum 45"), "{out}");

    // 5.4 activation ran confined, on the real project, and sessions got it.
    let root = a.0.display().to_string();
    assert!(
        out.contains(&format!("activation: {root} | hello from [activation].env")),
        "{out}"
    );
    let o = sh(&a, "echo \"$PIXI_PROJECT_ROOT|${PIXI_EXE-unset}\"");
    assert_eq!(text(&o).trim(), format!("{root}|unset"));

    // 5.3 the prefix is read-only and the host toolchain is absent.
    let (python, id) = installed_python(&a);
    let o = sh(&a, &format!("echo x >> '{python}'"));
    assert!(!o.status.success(), "a write to {python} succeeded");
    for tool in ["cc", "gcc", "ld", "git", "pixi"] {
        let o = sh(&a, &format!("command -v {tool}"));
        assert!(!o.status.success(), "{tool} resolves: {}", text(&o));
    }
    for tool in ["cc", "gcc", "ld", "git"] {
        let o = sh(&a, &format!("/usr/bin/{tool} --version"));
        assert!(!o.status.success(), "/usr/bin/{tool} ran: {}", text(&o));
    }
    let render = text(&devcroft(&a.0, &["policy", "--render"]));
    // `add-confined-materialization` 3.1: the object was installed confined,
    // its policy recorded and rendered after provisioning, with the lock's
    // channel host, and nothing left beside the object.
    assert!(store().join(&id).join("materialization.json").is_file());
    let (session, section) = render
        .split_once("\nmaterialization: (pixi's installer")
        .unwrap_or_else(|| panic!("no materialization section: {render}"));
    assert!(
        section
            .lines()
            .any(|l| l.contains("conda.anaconda.org")
                && l.trim_end().ends_with("materialization:pixi")),
        "{section}"
    );
    assert!(render.contains("resolution: at `up`, confined"), "{render}");
    // The installer's host tool is its own, never a session's.
    assert!(!session.contains("/usr/bin/codesign"), "{session}");
    for leftover in [format!(".{id}.tmp"), format!(".{id}.runtime")] {
        assert!(!store().join(&leftover).exists(), "{leftover} was left");
    }
    assert!(render.contains("provider:pixi"), "{render}");
    for line in render.lines() {
        let path = line.split_whitespace().next().unwrap_or("");
        assert!(
            path != "/usr/bin" && path != "/usr",
            "host program directory granted: {line}"
        );
    }

    // `embed-brush-runtime` 2.5: no shell in this environment, so `sh` is the
    // runtime's, by name and by path, its activation script ran in it, and no
    // `bash` answers for one.
    for lookup in ["sh (by name)", "/bin/sh"] {
        let line = entry(&render, lookup);
        assert!(
            line.contains(&format!("runtime:gen-{}:", devcroft::runtime::GENERATION)),
            "{lookup}: {render}"
        );
    }
    assert!(render.contains(" host 0,"), "{render}");
    let o = script(&a, "#!/bin/sh\necho from-shebang\n");
    assert!(text(&o).contains("from-shebang"), "{}", text(&o));
    for shebang in ["#!/bin/bash", "#!/usr/bin/env bash"] {
        let o = script(&a, &format!("{shebang}\necho ran-bash\n"));
        assert!(
            !o.status.success() && !text(&o).contains("ran-bash"),
            "{shebang}: {}",
            text(&o)
        );
    }

    // 5.4 staleness on an edited and on a deleted activation script.
    let script = a.0.join("scripts/activate.sh");
    let original = std::fs::read(&script).unwrap();
    std::fs::write(&script, b"export SAMPLE_ACTIVATED_IN=edited\n").unwrap();
    assert!(text(&devcroft(&a.0, &["status"])).contains("env: stale"));
    std::fs::remove_file(&script).unwrap();
    assert!(text(&devcroft(&a.0, &["status"])).contains("env: stale"));
    std::fs::write(&script, &original).unwrap();
    assert!(text(&devcroft(&a.0, &["status"])).contains("env: fresh"));

    // 5.2 two sandboxes of one recipe share one object, each with its own
    // home; the first `rm` keeps it.
    let b = project(&format!("pixib{pid}"), "");
    up(&b);
    assert_eq!(installed_python(&b).1, id, "same recipe, different object");
    let home = |p: &Project| text(&sh(p, "echo $HOME")).trim().to_owned();
    assert_ne!(home(&a), home(&b));
    let o = devcroft(&a.0, &["rm", "--yes"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(store().join(&id).join("complete.sha256").is_file());
    let o = devcroft(&b.0, &["exec", "--", "python", "check.py"]);
    assert!(text(&o).contains("sum 45"), "{}", text(&o));

    // The last `rm` removes it, with its lock file.
    let o = devcroft(&b.0, &["rm", "--yes"]);
    assert!(o.status.success(), "{}", text(&o));
    // **Unless a sandbox outside this test uses it too.** The object is keyed
    // on the recipe, and this test's recipe is the pixi sample's, so any
    // sandbox on the host made from that sample shares it, and keeping it is
    // then the behavior under test, not a failure (measured 2026-12-13: three
    // probe sandboxes held it, and this assertion failed with "survived its
    // last reference"). The interrupted-install check below forges a file
    // inside the object, so it must not run on one that others use: it would
    // break their environment.
    let others: Vec<String> = devcroft::lifecycle::list_recorded_sandboxes()
        .unwrap()
        .into_iter()
        .filter(|(_, meta)| meta.pixi_object_id.as_deref() == Some(id.as_str()))
        .map(|(name, _)| name)
        .collect();
    if !others.is_empty() {
        assert!(
            store().join(&id).join("complete.sha256").is_file(),
            "object {id} was removed while {others:?} still use it"
        );
        eprintln!(
            "skipping: the last-reference removal and the interrupted-install check, \
             because sandbox(es) {others:?} outside this test use object {id}"
        );
        return;
    }
    assert!(
        !store().join(&id).exists(),
        "object {id} survived its last reference"
    );
    assert!(!store().join(format!(".{id}.lock")).exists());

    // 5.2 an interrupted installation (no completion record) is removed
    // under the object lock and installed again.
    let half = store().join(&id).join(".pixi/envs/default/bin");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join("python"), "#!/bin/sh\necho forged\n").unwrap();
    up(&a);
    let o = devcroft(&a.0, &["exec", "--", "python", "check.py"]);
    assert!(text(&o).contains("sum 45"), "{}", text(&o));
}

#[test]
fn refusals_that_need_no_installation() {
    let _store = serialized();
    if !qualified_host() {
        return;
    }
    let pid = std::process::id();

    // 5.3 a write grant over the artifact store fails at config.
    let overlap_root = PathBuf::from(std::env::var("HOME").unwrap())
        .join(".local/share/devcroft-artifacts")
        .join(format!("pixi-overlap-{pid}"));
    let _ = std::fs::remove_dir_all(&overlap_root);
    std::fs::create_dir_all(&overlap_root).unwrap();
    let p = Project(overlap_root.clone());
    std::fs::write(
        overlap_root.join("devcroft.toml"),
        format!("[sandbox]\nname = \"pixiw{pid}\"\n[env]\nprovider = \"pixi\"\n[network]\ndefault = \"deny\"\n"),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&p.0).unwrap().sha256;
    let trust = devcroft(&p.0, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    let o = devcroft(&p.0, &["up"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("devcroft-artifacts"), "{}", text(&o));

    // 5.1 `[env.pixi]` under another provider, and an unknown key, fail at config.
    let q = project(&format!("pixic{pid}"), "");
    std::fs::write(
        q.0.join("devcroft.toml"),
        format!("[sandbox]\nname = \"pixic{pid}\"\n[env]\nprovider = \"flox\"\n[env.pixi]\nenvironment = \"default\"\n"),
    )
    .unwrap();
    let o = devcroft(&q.0, &["up"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("env.pixi"), "{}", text(&o));
    std::fs::write(
        q.0.join("devcroft.toml"),
        format!("[sandbox]\nname = \"pixic{pid}\"\n[env]\nprovider = \"pixi\"\n[env.pixi]\nenviroment = \"default\"\n"),
    )
    .unwrap();
    let o = devcroft(&q.0, &["up"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    assert!(text(&o).contains("env.pixi.enviroment"), "{}", text(&o));

    // A PyPI wheel the lock records no hash for is refused at provider, by
    // name (PyPI itself is admitted since add-confined-materialization 3.2).
    let r = project(&format!("pixip{pid}"), "");
    let lock = std::fs::read_to_string(r.0.join("pixi.lock")).unwrap();
    let platform = if cfg!(target_os = "macos") {
        "osx-arm64"
    } else {
        "linux-aarch64"
    };
    let marker = format!("      {platform}:\n");
    let pypi = "      - pypi: https://files.pythonhosted.org/packages/d9/5a/e7c31adbe875f2abbb91bd84cf2dc52d792b5a01506781dbcf25c91daf11/six-1.16.0-py2.py3-none-any.whl\n";
    std::fs::write(
        r.0.join("pixi.lock"),
        lock.replacen(&marker, &format!("{marker}{pypi}"), 1),
    )
    .unwrap();
    let o = devcroft(&r.0, &["up"]);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    assert!(
        text(&o).contains("six-1.16.0-py2.py3-none-any.whl: the lock records no SHA-256"),
        "{}",
        text(&o)
    );

    // 5.5 a declared service port under pixi fails at config.
    let s = project(
        &format!("pixis{pid}"),
        "[network.services.web]\nport = 8080\n",
    );
    let o = devcroft(&s.0, &["up"]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));

    // 5.5 a flox manifest's services beside a pixi selection fail at
    // provider, naming them, unless `--skip-hooks` says they would not start.
    let f = project(&format!("pixif{pid}"), "");
    std::fs::create_dir_all(f.0.join(".flox/env")).unwrap();
    std::fs::write(
        f.0.join(".flox/env/manifest.toml"),
        "version = 1\n[services]\nweb.command = \"true\"\n",
    )
    .unwrap();
    let o = devcroft(&f.0, &["up"]);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    assert!(text(&o).contains("web"), "{}", text(&o));
    let o = devcroft(&f.0, &["up", "--skip-hooks"]);
    assert!(o.status.success(), "{}", text(&o));
}

/// `samples/pixi-go-sample`: a Go service with its whole toolchain from the
/// environment (go, golangci-lint, make, git, curl, jq, coreutils). `make
/// check` lints, vets, tests and builds; `make smoke` serves on the declared
/// loopback port and queries it. No host tool is reachable.
#[test]
fn go_sample_builds_lints_tests_and_serves_from_the_environment_alone() {
    let _store = serialized();
    if !qualified_host() {
        return;
    }
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/pixi-go-sample");
    let name = format!("pixigo{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-pixi-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    let status = Command::new("cp")
        .arg("-R")
        .arg(&sample)
        .arg(&dir)
        .status()
        .unwrap();
    assert!(status.success());
    let dir = dir.canonicalize().unwrap();
    for leftover in [".devcroft", ".bin", ".pixi"] {
        let _ = std::fs::remove_dir_all(dir.join(leftover));
    }
    let manifest = std::fs::read_to_string(dir.join("devcroft.toml")).unwrap();
    std::fs::write(
        dir.join("devcroft.toml"),
        manifest.replace("name = \"pixigo\"", &format!("name = \"{name}\"")),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&dir).unwrap().sha256;
    let trust = devcroft(&dir, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    let p = Project(dir);

    up(&p);
    let o = devcroft(&p.0, &["exec", "--", "make", "tools"]);
    let tools = text(&o);
    assert!(o.status.success(), "{tools}");
    for line in tools.lines() {
        assert!(
            line.contains("/devcroft-artifacts/pixi/"),
            "tool outside the prefix: {line}"
        );
    }
    let o = devcroft(&p.0, &["exec", "--", "make", "check"]);
    assert!(o.status.success(), "make check: {}", text(&o));
    assert!(text(&o).contains("0 issues."), "{}", text(&o));
    let o = devcroft(&p.0, &["exec", "--", "make", "smoke"]);
    assert!(text(&o).contains("smoke ok:"), "make smoke: {}", text(&o));
    let o = sh(&p, "/usr/bin/git --version");
    assert!(!o.status.success(), "host git ran: {}", text(&o));
}

/// `add-confined-materialization` 3.2: the default pyproject layout, with
/// a PyPI dependency and the project's own editable install, materializes
/// confined. The project imports from its own directory, the wheel from
/// the object, and `up` writes nothing into the project.
#[test]
fn the_default_pyproject_layout_installs_confined() {
    let _store = serialized();
    if !qualified_host() {
        return;
    }
    let name = format!("pixipy{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("devcroft-pixi-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/proj")).unwrap();
    let dir = dir.canonicalize().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pixi-pyproject");
    for file in ["pyproject.toml", "pixi.lock", "src/proj/__init__.py"] {
        std::fs::copy(fixture.join(file), dir.join(file)).unwrap();
    }
    std::fs::write(
        dir.join("devcroft.toml"),
        format!(
            "[sandbox]\nname = \"{name}\"\n[env]\nprovider = \"pixi\"\n\
             [network]\ndefault = \"deny\"\n"
        ),
    )
    .unwrap();
    let sha = devcroft::config::load_verified_at(&dir).unwrap().sha256;
    let trust = devcroft(&dir, &["trust", "--yes", "--sha256", &sha]);
    assert!(trust.status.success(), "trust failed: {}", text(&trust));
    let before: Vec<_> = walk(&dir);
    let p = Project(dir);
    up(&p);
    // Before any session runs: Python writing `__pycache__` there is the
    // session's, which may write the project.
    let mut after = walk(&p.0);
    let o = devcroft(
        &p.0,
        &[
            "exec",
            "--",
            "python",
            "-c",
            "import proj, six; print(proj.GREETING); print(proj.__file__); print(six.__version__)",
        ],
    );
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("hello from the editable project"), "{out}");
    assert!(
        out.contains(&format!("{}/src/proj/__init__.py", p.0.display())),
        "{out}"
    );
    assert!(out.contains("1.16.0"), "{out}");
    after.retain(|f| !f.starts_with("devcroft.toml") && !f.starts_with(".devcroft"));
    let mut before = before;
    before.retain(|f| !f.starts_with("devcroft.toml") && !f.starts_with(".devcroft"));
    assert_eq!(before, after, "up wrote into the project");
    // 3.4: the editable project is pinned by version only, said once at
    // `up` and listed by `status`; the rest are counted as bytes.
    let status = text(&devcroft(&p.0, &["status"]));
    assert!(
        status.contains("pixi package proj: pin: version"),
        "{status}"
    );
    assert!(
        status.contains("pixi packages pinned by bytes: "),
        "{status}"
    );
    let render = text(&devcroft(&p.0, &["policy", "--render"]));
    let section = render
        .split("\nmaterialization: (pixi's installer")
        .nth(1)
        .unwrap_or_else(|| panic!("no materialization section: {render}"));
    assert!(
        section.contains("pixi package proj: pin: version"),
        "{section}"
    );
    assert!(
        section
            .lines()
            .any(|l| l.trim_start().starts_with("pypi.org")
                && l.trim_end().ends_with("materialization:pixi:pypi")),
        "{section}"
    );
}

/// Every file under `dir`, relative, sorted.
fn walk(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else {
                out.push(path.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

/// `add-confined-materialization` 3.5, measured: a `[[credentials.broker]]`
/// for a Conda channel's host sends every package request through the
/// broker's endpoint, as a pixi mirror presenting the route's token from
/// rattler's auth file, and never through a `CONNECT` tunnel. The lock's
/// URLs and hashes are unchanged and still verified: a wrong hash fails.
/// The channel is public and tolerates the extra header, so no private
/// server is needed.
#[test]
fn a_brokered_channel_is_fetched_through_the_broker_and_still_verified() {
    let _store = serialized();
    if !qualified_host() {
        return;
    }
    let pid = std::process::id();
    let config = std::env::temp_dir().join(format!("devcroft-pixi-broker-config-{pid}"));
    std::fs::create_dir_all(config.join("devcroft")).unwrap();
    std::fs::write(
        config.join("devcroft/config.toml"),
        "[[credentials.broker]]\nhost = \"conda.anaconda.org\"\nheader = \"authorization\"\n\
         env = \"MATERIALIZE_BROKER_TEST_KEY\"\n\
         endpoint_env = \"MATERIALIZE_BROKER_TEST_URL\"\n",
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
        let p = project(name, "allow = [\"conda.anaconda.org\"]\n");
        // A lock no other test has, so this installs rather than reusing.
        let text = std::fs::read_to_string(p.0.join("pixi.lock")).unwrap();
        std::fs::write(
            p.0.join("pixi.lock"),
            lock(format!("{text}# broker {name}\n")),
        )
        .unwrap();
        p
    };

    let p = brokered(&format!("pixibroker{pid}"), &|l| l);
    let o = run(&p, &["up"]);
    assert!(o.status.success(), "up: {}", text(&o));
    let logs = text(&run(&p, &["logs"]));
    let egress: Vec<&str> = logs
        .lines()
        .filter(|l| l.starts_with("[materialize pixi egress]"))
        .collect();
    assert!(
        egress.iter().any(|l| l.contains("route=broker0")),
        "no request went through the broker: {egress:?}"
    );
    assert!(
        !egress
            .iter()
            .any(|l| l.contains("host=conda.anaconda.org port=443")),
        "a CONNECT to the brokered host: {egress:?}"
    );
    let o = run(&p, &["exec", "--", "python", "-c", "print(1)"]);
    assert!(o.status.success(), "{}", text(&o));
    let _ = run(&p, &["rm", "--yes"]);

    // Control: with every package's hash wrong, whatever is fetched through
    // the broker fails verification.
    let q = brokered(&format!("pixibrokerbad{pid}"), &|l| {
        l.lines()
            .map(|line| match line.strip_prefix("  sha256: ") {
                Some(hash) if hash.len() == 64 => {
                    let flipped = if hash.starts_with('0') { "1" } else { "0" };
                    format!("  sha256: {flipped}{}\n", &hash[1..])
                }
                _ => format!("{line}\n"),
            })
            .collect()
    });
    let o = run(&q, &["up"]);
    assert_eq!(
        o.status.code(),
        Some(3),
        "a wrong hash installed: {}",
        text(&o)
    );
    assert!(
        text(&o).contains(", got"),
        "not a hash mismatch: {}",
        text(&o)
    );
    let _ = run(&q, &["rm", "--yes"]);
    let _ = std::fs::remove_dir_all(&config);
}

#[cfg(target_os = "macos")]
fn has_verified_host_macos_sdk() -> bool {
    [
        "/Library/Developer/CommandLineTools/SDKs",
        "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs",
    ]
    .iter()
    .any(|root| {
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                s.starts_with("MacOSX")
                    && s.ends_with(".sdk")
                    && entry.path().join("SDKSettings.json").is_file()
            })
    })
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sdk_grants_canonical_sdk_noexec_and_exports_env_without_toolchain_exec() {
    let _store = serialized();
    if !qualified_host() || !has_verified_host_macos_sdk() {
        eprintln!(
            "skipping: host is not qualified for pixi or has no verified macOS SDK under CommandLineTools/Xcode"
        );
        return;
    }

    let p = project("macos-sdk-ok", "[env.pixi]\nmacos_sdk = true\n");
    let up_out = up(&p);
    assert!(up_out.contains("guarantee: artifact"), "{up_out}");

    // `policy --render` shows the canonical SDK grant with `host:macos-sdk (no-exec)`
    // and never grants CommandLineTools itself or host `/usr/bin`.
    let pol = devcroft(&p.0, &["policy", "--render"]);
    assert!(
        pol.status.success(),
        "policy --render failed: {}",
        text(&pol)
    );
    let rendered = text(&pol);
    let sdk_lines: Vec<&str> = rendered
        .lines()
        .filter(|l| l.contains("host:macos-sdk"))
        .collect();
    assert_eq!(
        sdk_lines.len(),
        1,
        "expected 1 host:macos-sdk line:\n{rendered}"
    );
    assert!(
        sdk_lines[0].contains("/SDKs/MacOSX")
            && sdk_lines[0].contains(".sdk")
            && sdk_lines[0].contains("host:macos-sdk (no-exec)"),
        "unexpected host:macos-sdk line: {}",
        sdk_lines[0]
    );
    let runtime_fs_section = rendered
        .split("filesystem.deny:")
        .next()
        .unwrap_or(&rendered);
    assert!(
        !runtime_fs_section.lines().any(|l| l
            .trim_start()
            .starts_with("/Library/Developer/CommandLineTools ")),
        "CommandLineTools parent dir must not be granted:\n{runtime_fs_section}"
    );
    assert!(
        !runtime_fs_section
            .lines()
            .any(|l| l.trim_start().starts_with("/usr/bin")),
        "/usr/bin must not be granted at runtime:\n{runtime_fs_section}"
    );
    let base_runtime_section = rendered
        .split("base.runtime ")
        .nth(1)
        .and_then(|s| s.split("\n\n").next())
        .expect("policy --render should include base.runtime section");
    assert!(
        base_runtime_section.contains("host 0,") && !base_runtime_section.contains("host:/"),
        "base.runtime must contain zero host: provenance entries:\n{base_runtime_section}"
    );

    // `doctor` reports the resolved SDK path and version.
    let doc = devcroft(&p.0, &["doctor"]);
    assert!(doc.status.success(), "doctor failed: {}", text(&doc));
    let doc_text = text(&doc);
    assert!(
        doc_text.contains("macOS SDK ") && doc_text.contains("/SDKs/MacOSX"),
        "doctor must surface resolved macOS SDK:\n{doc_text}"
    );

    // Direct `exec` (no shell wrapper) sees captured SDKROOT and CONDA_BUILD_SYSROOT.
    let direct_sdkroot = devcroft(&p.0, &["exec", "--", "printenv", "SDKROOT"]);
    assert!(direct_sdkroot.status.success(), "{}", text(&direct_sdkroot));
    let sdkroot = String::from_utf8_lossy(&direct_sdkroot.stdout)
        .trim()
        .to_owned();
    assert!(
        sdkroot.contains("/SDKs/MacOSX") && sdkroot.ends_with(".sdk"),
        "unexpected SDKROOT={sdkroot:?}"
    );
    assert!(
        rendered.contains(&sdkroot),
        "rendered policy should match resolved SDKROOT={sdkroot}:\n{rendered}"
    );

    let direct_sysroot = devcroft(&p.0, &["exec", "--", "printenv", "CONDA_BUILD_SYSROOT"]);
    assert!(direct_sysroot.status.success(), "{}", text(&direct_sysroot));
    assert_eq!(
        String::from_utf8_lossy(&direct_sysroot.stdout).trim(),
        sdkroot
    );

    let settings_path = format!("{sdkroot}/SDKSettings.json");
    let why_out = devcroft(&p.0, &["why", "--path", &settings_path, "--op", "read"]);
    assert!(why_out.status.success(), "why failed: {}", text(&why_out));
    let why_text = text(&why_out);
    assert!(
        why_text.contains("host:macos-sdk"),
        "devcroft why must attribute $SDKROOT/SDKSettings.json to host:macos-sdk:\n{why_text}"
    );

    // Sandbox can read SDK headers/metadata under $SDKROOT, while host clang remains denied.
    let probe = sh(
        &p,
        "head -c 32 \"$SDKROOT/SDKSettings.json\" >/dev/null && \
         test -r \"$SDKROOT/usr/include/stdio.h\" && \
         ! /Library/Developer/CommandLineTools/usr/bin/clang --version >/dev/null 2>&1 && \
         ! /usr/bin/clang --version >/dev/null 2>&1",
    );
    assert!(
        probe.status.success(),
        "sandbox SDK/clang probe failed: {}",
        text(&probe)
    );

    let rm_out = devcroft(&p.0, &["rm", "--yes"]);
    assert!(rm_out.status.success(), "rm failed: {}", text(&rm_out));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_sdk_missing_version_fails_at_layer_provider_before_state() {
    let _store = serialized();
    if !qualified_host() {
        eprintln!("skipping: host is not qualified for pixi");
        return;
    }

    let p = project("macos-sdk-missing", "[env.pixi]\nmacos_sdk = \"99.0\"\n");
    let out = devcroft(&p.0, &["up"]);
    assert!(!out.status.success(), "missing SDK version must fail");
    assert_eq!(
        out.status.code(),
        Some(3),
        "missing SDK version must fail at layer provider (exit 3): {}",
        text(&out)
    );
    let body = text(&out);
    assert!(
        body.contains("provider") && body.contains("99.0") && body.contains("discovered versions"),
        "error should name layer provider, missing version, and discovered versions:\n{body}"
    );
    let state_dir = devcroft::lifecycle::StatePaths::new("macos-sdk-missing")
        .unwrap()
        .root;
    assert!(
        !state_dir.exists(),
        "failed provider resolution must leave no state dir at {}",
        state_dir.display()
    );
}
