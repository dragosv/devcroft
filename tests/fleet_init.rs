//! `add-linux-agent-fleet` D2: the init helper, as an agent sees it.
//!
//! Each test starts real agents through `fleet::init::spawn` (clone3
//! into fresh namespaces and a cgroup leaf, then `__fleet_init` as PID 1)
//! and asserts from *inside* the agent: what it can see, what it can
//! signal, what capabilities it holds, which fds it holds.
//!
//! Two gates, both asking less than the tests assert. A delegated cgroup
//! root, the same opt-in as `tests/fleet_cgroup.rs`. And a host that can
//! mount a fresh procfs in a user+PID namespace, checked with util-linux's
//! `unshare --mount-proc`, an independent implementation. Docker's
//! default /proc masking refuses that (EPERM), which is why the
//! devcontainer runs with `systempaths=unconfined`.

#![cfg(target_os = "linux")]

use devcroft::fleet::cgroup::{FleetNode, Leaf, Limits, Teardown};
use devcroft::fleet::init::{self, Agent, AgentSpec, Stdio, View};
use devcroft::policy::CapabilityPlan;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn capable_host() -> Option<PathBuf> {
    let Some(root) = std::env::var_os("DEVCROFT_TEST_CGROUP_ROOT").map(PathBuf::from) else {
        eprintln!(
            "skipping: DEVCROFT_TEST_CGROUP_ROOT is not set (no delegated cgroup to test in)"
        );
        return None;
    };
    let own = devcroft::fleet::cgroup::own_cgroup().ok()?;
    if !own.starts_with(&root) {
        eprintln!(
            "skipping: this process is in {}, outside {}; run `sudo cgroup-delegate enter $$` first",
            own.display(),
            root.display()
        );
        return None;
    }
    let proc_ok = Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--pid",
            "--fork",
            "--mount",
            "--mount-proc",
            "true",
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !proc_ok {
        eprintln!(
            "skipping: this host cannot mount a fresh /proc in a user+PID namespace \
             (Docker's /proc masking; the devcontainer needs systempaths=unconfined)"
        );
        return None;
    }
    Some(root)
}

/// A per-test fleet node, emptied and removed even when a test fails.
struct Scratch(FleetNode);

impl Scratch {
    fn new(root: &Path, tag: &str) -> Scratch {
        let name = format!("devcroft-init-test-{}-{tag}", std::process::id());
        Scratch(FleetNode::create(root, &name).expect("preflight on the delegated root"))
    }
    fn leaf(&self, name: &str) -> Leaf {
        self.0.create_leaf(name, &Limits::default()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let Ok(entries) = std::fs::read_dir(self.0.path()) else {
            return;
        };
        for leaf in entries.flatten().filter(|e| e.path().is_dir()) {
            let _ = std::fs::write(leaf.path().join("cgroup.kill"), "1");
            std::thread::sleep(Duration::from_millis(50));
            let _ = std::fs::remove_dir(leaf.path());
        }
        let _ = std::fs::remove_dir(self.0.path());
    }
}

/// A plan like `up` compiles for a project whose manifest grants `.` and
/// reads `read`, with the host's `/usr` standing in for a provider closure
/// (merged `/usr` makes that `sh`, `cat` and the loader).
fn plan(read: &[&str]) -> CapabilityPlan {
    let mut grants: Vec<String> = vec!["/usr".to_owned()];
    grants.extend(read.iter().map(|r| (*r).to_owned()));
    let (manifest, _) = devcroft::config::parse(
        "[sandbox]\nname = \"fleet-agent\"\n\n[env]\nprovider = \"flox\"\n",
    )
    .unwrap();
    devcroft::policy::compile(&manifest)
        .with_provider_grants("flox", &grants)
        .to_capability_plan()
}

/// A project directory and an empty view root, removed on drop.
struct Dirs(PathBuf, PathBuf);

impl Dirs {
    fn new(tag: &str) -> Dirs {
        let base = std::env::temp_dir().join(format!("devcroft-init-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (project, view) = (base.join("project"), base.join("view"));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&view).unwrap();
        Dirs(project, view)
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

/// `sh -c script` in the project root, on the host's root (no view), with
/// `/proc` readable so the tests can look at the agent from inside it.
/// A restricted process reads nothing under `/proc` without that grant.
fn spec(dirs: &Dirs, script: &str) -> AgentSpec {
    AgentSpec {
        command: vec!["sh".into(), "-c".into(), script.into()],
        env: vec![("PATH".into(), std::env::var("PATH").unwrap())],
        cwd: Some(dirs.0.clone()),
        hostname: "agent".into(),
        plan: plan(&["/proc"]),
        project_root: dirs.0.clone(),
        relay_port: None,
        view: None,
        timeout_secs: None,
        host_network: false,
    }
}

/// Start an agent with its stdout on a pipe.
fn start(leaf: &Leaf, spec: &AgentSpec) -> (Agent, std::io::PipeReader) {
    let (r, w) = std::io::pipe().unwrap();
    let stdio = Stdio {
        stdout: Some(w.into()),
        stderr: None,
        inherit: Vec::new(),
        lifeline: None,
        report: None,
    };
    let agent = init::spawn(Path::new(env!("CARGO_BIN_EXE_devcroft")), leaf, spec, stdio).unwrap();
    (agent, r)
}

fn run(leaf: &Leaf, spec: &AgentSpec) -> (i32, String) {
    let (agent, mut out) = start(leaf, spec);
    let mut s = String::new();
    out.read_to_string(&mut s).unwrap();
    let status = agent.wait().unwrap();
    (
        status.code().expect("the helper exits, it is not killed"),
        s,
    )
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_agent_is_alone_in_its_namespaces_and_holds_nothing() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "alone");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("alone");
    // An fd the supervisor leaked, CLOEXEC cleared for some other child:
    // the helper must close it before the agent's command can inherit it.
    // At a high number on purpose: a low one (the first attempt got fd 3)
    // is overwritten by the clone's own `dup2` plan and proves nothing.
    let marker = dirs.0.parent().unwrap().join("leaked-fd-marker");
    let file = std::fs::File::create(&marker).unwrap();
    // SAFETY: F_DUPFD returns a new fd this test owns, without CLOEXEC.
    let leaked = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&file), libc::F_DUPFD, 200) };
    assert!(leaked >= 200);
    let (code, out) = run(
        &leaf,
        &spec(
            &dirs,
            "echo pid=$$; \
             cat /proc/self/cgroup; \
             cat /proc/sys/kernel/hostname; \
             echo procs=$(ls /proc | grep -c '^[0-9]'); \
             grep CapEff /proc/self/status; \
             grep NoNewPrivs /proc/1/status; \
             for f in /proc/$$/fd/*; do readlink $f || :; done",
        ),
    );
    assert_eq!(code, 0, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    // The helper is 1; the command is the first thing it starts.
    assert_eq!(lines[0], "pid=2", "{out}");
    // Its cgroup namespace is rooted at its leaf.
    assert_eq!(lines[1], "0::/", "{out}");
    assert_eq!(lines[2], "agent", "{out}");
    // The fresh /proc lists the helper, sh and the pipeline's commands,
    // not the host.
    let procs: usize = lines[3].trim_start_matches("procs=").parse().unwrap();
    assert!(procs <= 5, "{procs} processes visible: {out}");
    // uid 0 in its namespace, and no capabilities (SECBIT_NOROOT).
    assert_eq!(
        lines[4].split_whitespace().nth(1),
        Some("0000000000000000"),
        "{out}"
    );
    // PID 1 applied the ruleset to itself, not only to the command: nono
    // sets no_new_privs as part of restricting.
    assert_eq!(lines[5].split_whitespace().nth(1), Some("1"), "{out}");
    // No cgroup fd, config pipe or status pipe survived into the agent.
    // (The glob also lists the fd sh read the directory through, which is
    // closed by the time readlink runs, hence the `|| :`.)
    // SAFETY: the fd this test duplicated above.
    unsafe { libc::close(leaked) };
    drop(file);
    for fd in &lines[6..] {
        assert!(
            !fd.contains("cgroup"),
            "a cgroup fd leaked into the agent: {out}"
        );
        assert!(
            !fd.contains("leaked-fd-marker"),
            "a supervisor fd leaked into the agent: {out}"
        );
    }
    assert!(lines.len() <= 6 + 4, "unexpected fds in the agent: {out}");
    assert_eq!(leaf.kill().unwrap(), Teardown::Removed);
}

#[test]
fn on_the_host_root_the_plan_still_refuses_what_it_does_not_grant() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "enforced");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("enforced");
    let repo = env!("CARGO_MANIFEST_DIR");
    let mut s = spec(
        &dirs,
        &format!(
            "test -e {repo}/Cargo.toml && echo REPO_VISIBLE; \
             cat {repo}/Cargo.toml >/dev/null 2>&1 && echo REPO_READ; \
             cat /proc/self/status >/dev/null 2>&1 && echo PROC_READ; \
             echo x > written && echo PROJECT_WRITTEN; \
             true"
        ),
    );
    s.plan = plan(&[]);
    let (code, out) = run(&leaf, &s);
    assert_eq!(code, 0, "{out}");
    // D2a's host-root strategy: an ungranted path stays visible...
    assert!(out.contains("REPO_VISIBLE"), "{out}");
    // ...and is refused by Landlock, like /proc without a grant.
    assert!(
        !out.contains("REPO_READ"),
        "an ungranted path was readable: {out}"
    );
    assert!(
        !out.contains("PROC_READ"),
        "an ungranted /proc was readable: {out}"
    );
    assert!(out.contains("PROJECT_WRITTEN"), "{out}");
}

#[test]
fn agents_cannot_see_or_signal_each_other() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "pair");
    let (b_leaf, a_leaf) = (node.leaf("b"), node.leaf("a"));
    let (b_dirs, a_dirs) = (Dirs::new("pair-b"), Dirs::new("pair-a"));
    let (b, mut b_out) = start(&b_leaf, &spec(&b_dirs, "echo up; exec sleep 30"));
    let mut line = String::new();
    BufReader::new(&mut b_out).read_line(&mut line).unwrap();

    let (code, out) = run(
        &a_leaf,
        &spec(
            &a_dirs,
            &format!(
                "cat /proc/[0-9]*/comm; if kill -0 {} 2>/dev/null; then echo SIGNALLED; fi",
                b.pid()
            ),
        ),
    );
    assert_eq!(code, 0, "{out}");
    // Its own processes are listed, so the loop below checks something.
    assert!(out.lines().any(|l| l == "sh"), "{out}");
    for comm in out.lines() {
        assert!(
            ["devcroft", "sh", "cat"].contains(&comm),
            "agent a sees a process that is not its own: {comm:?} in {out}"
        );
    }
    b.signal(libc::SIGKILL).unwrap();
    b.wait().unwrap();
}

#[test]
fn the_commands_exit_status_is_the_agents() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "exit");
    let dirs = Dirs::new("exit");
    let (code, _) = run(&node.leaf("a"), &spec(&dirs, "exit 7"));
    assert_eq!(code, 7);
}

#[test]
fn sigterm_reaches_the_command_through_pid_1() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "term");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("term");
    let (agent, out) = start(
        &leaf,
        &spec(
            &dirs,
            "trap 'exit 42' TERM; echo ready; while :; do sleep 0.05; done",
        ),
    );
    let mut line = String::new();
    BufReader::new(out).read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
    // PID 1 ignores signals it has no handler for: without forwarding,
    // this would do nothing and the wait would hang.
    agent.signal(libc::SIGTERM).unwrap();
    assert_eq!(agent.wait().unwrap().code(), Some(42));
}

#[test]
fn the_namespace_ends_with_its_command() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "ends");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("ends");
    // Two background processes outlive the command, then the command exits.
    let (code, _) = run(&leaf, &spec(&dirs, "sleep 300 & sleep 300 & exit 0"));
    assert_eq!(code, 0);
    // PID 1 exited, so the kernel killed the rest of the namespace.
    wait_until("the leaf is empty", || !leaf.populated().unwrap());
    assert_eq!(leaf.kill().unwrap(), Teardown::Removed);
}

#[test]
fn a_failing_step_is_reported_by_name() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "fail");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("fail");
    let exe = Path::new(env!("CARGO_BIN_EXE_devcroft"));

    let mut bad = spec(&dirs, "true");
    bad.hostname = "x".repeat(100); // over HOST_NAME_MAX
    let err = init::spawn(exe, &leaf, &bad, Stdio::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("sethostname"), "{err}");
    wait_until("the leaf is empty", || !leaf.populated().unwrap());

    bad = spec(&dirs, "true");
    bad.command = vec!["/nonexistent/agent".into()];
    let err = init::spawn(exe, &leaf, &bad, Stdio::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("start \"/nonexistent/agent\""), "{err}");
}

#[test]
fn with_a_view_an_agent_sees_exactly_its_grants() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "view");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("view");
    let repo = env!("CARGO_MANIFEST_DIR");
    let mut s = spec(
        &dirs,
        &format!(
            "echo mounts=$(cut -d' ' -f5 /proc/self/mountinfo | tr '\\n' ' '); \
             echo procs=$(ls /proc | grep -c '^[0-9]'); \
             pwd; \
             test -e {repo} && echo REPO_VISIBLE; \
             test -e /etc/passwd && echo PASSWD_VISIBLE; \
             echo x > /tmp/scratch && echo TMP_WRITTEN; \
             echo written > marker"
        ),
    );
    s.view = Some(View {
        root: dirs.1.clone(),
        proxy_socket: None,
        workspace: None,
        identity: None,
        runtime: Default::default(),
    });
    let (code, out) = run(&leaf, &s);
    assert_eq!(code, 0, "{out}");
    let lines: Vec<&str> = out.lines().collect();

    // Every mount in the agent's namespace is one of its plan's grants, or
    // one the view makes for itself (its root, /proc, /tmp and /dev). Read from the agent's own mountinfo: listing `/`
    // is refused, since nothing grants it, so the view cannot be
    // enumerated from inside by walking it.
    let grants: Vec<PathBuf> = s
        .plan
        .resolved_grants(&dirs.0)
        .unwrap()
        .into_iter()
        .map(|g| g.path)
        .collect();
    // `setup_dev`'s minimal /dev (its own nodes and devpts) is the view's,
    // covered by that function's tests rather than by the plan.
    let own = |m: &str| m == "/" || m == "/proc" || m == "/tmp" || m.starts_with("/dev");
    let mounts: Vec<&str> = lines[0]
        .trim_start_matches("mounts=")
        .split_whitespace()
        .collect();
    assert!(mounts.contains(&"/usr"), "{out}");
    for m in &mounts {
        assert!(
            own(m) || grants.iter().any(|g| g == Path::new(m)),
            "{m:?} is mounted in the view but is not a grant: {out}"
        );
    }
    assert!(
        !out.contains("REPO_VISIBLE"),
        "an ungranted path is in the view: {out}"
    );
    assert!(
        !out.contains("PASSWD_VISIBLE"),
        "an ungranted path is in the view: {out}"
    );
    // The view's /proc is the fresh one.
    let procs: usize = lines[1].trim_start_matches("procs=").parse().unwrap();
    assert!(procs <= 5, "{procs} processes visible: {out}");
    assert_eq!(Path::new(lines[2]), dirs.0);
    // The view's /tmp is its own tmpfs, which exists only inside the
    // agent's mount namespace. The baseline's /tmp rule covers it only
    // because the ruleset was built after the view.
    assert!(
        out.contains("TMP_WRITTEN"),
        "the view's private /tmp was refused: {out}"
    );

    // The project root is the host's, writable, and what the agent writes
    // is owned by the real user (the identity map).
    let marker = dirs.0.join("marker");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "written\n");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&marker).unwrap().uid(), unsafe {
        libc::getuid()
    });
    // Everything was mounted inside the agent's namespace.
    assert_eq!(std::fs::read_dir(&dirs.1).unwrap().count(), 0);
}

/// The keeper, as fleet will run it: `__keeper` as the agent's command,
/// its control and SSH sockets bound here, by the supervisor, before any
/// restriction exists, and handed in as inherited fds. A session then goes
/// through the ordinary keeper protocol and runs inside the agent.
#[test]
fn the_keeper_runs_as_the_agents_command_and_serves_sessions() {
    use devcroft::keeper::protocol::{self, Frame, SpawnRequest};
    use std::os::unix::net::{UnixListener, UnixStream};

    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "keeper");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("keeper");
    let exe = Path::new(env!("CARGO_BIN_EXE_devcroft"));

    // Bound on the host, before the agent exists: the sockets stay
    // reachable from out here only because they predate its restriction.
    let state = dirs.0.parent().unwrap().join("state");
    std::fs::create_dir(&state).unwrap();
    let control_path = state.join("control.sock");
    let control = UnixListener::bind(&control_path).unwrap();
    let ssh_path = state.join("ssh.sock");
    let ssh = UnixListener::bind(&ssh_path).unwrap();

    // What `up` compiles, including the grant that lets the keeper binary
    // be exec'd inside the view.
    let (manifest, _) = devcroft::config::parse(
        "[sandbox]\nname = \"fleet-keeper\"\n\n[env]\nprovider = \"flox\"\n",
    )
    .unwrap();
    let plan = devcroft::policy::compile(&manifest)
        .with_provider_grants("flox", &["/usr".to_owned()])
        .with_own_procfs()
        .with_keeper_exe_grant(exe.to_string_lossy().into_owned())
        .to_capability_plan();

    // Exactly the environment `up` gives its keeper, from the same
    // function, and real SSH key material on the same pipe, so the SSH
    // server starts too.
    let keys = dirs.0.parent().unwrap().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let lf = russh::keys::ssh_key::LineEnding::LF;
    let host_key = devcroft::ssh::generate_host_key(&keys.join("host"))
        .unwrap()
        .to_openssh(lf)
        .unwrap();
    let client =
        devcroft::ssh::ensure_client_keypair(&keys.join("id"), &keys.join("id.pub")).unwrap();
    let authorized = client.public_key().to_openssh().unwrap();
    let provider_env =
        std::collections::BTreeMap::from([("PATH".to_owned(), std::env::var("PATH").unwrap())]);
    let env = devcroft::lifecycle::KeeperEnv {
        env: &provider_env,
        unset: &[],
        plan: &plan,
        shell: Path::new("/usr/bin/sh"),
        services: None,
        hooks: &[],
        project_root: &dirs.0,
        sandbox_home: &dirs.0,
        relay: None,
    }
    .vars()
    .into_iter()
    .map(|(k, v)| {
        (
            k.to_string_lossy().into_owned(),
            v.to_string_lossy().into_owned(),
        )
    })
    .collect();

    let first = init::FIRST_INHERITED_FD;
    let spec = AgentSpec {
        command: vec![
            exe.to_string_lossy().into_owned(),
            "__keeper".into(),
            first.to_string(),
            (first + 1).to_string(),
            (first + 2).to_string(),
        ],
        env,
        cwd: Some(dirs.0.clone()),
        hostname: "agent".into(),
        plan,
        project_root: dirs.0.clone(),
        relay_port: None,
        view: Some(View {
            root: dirs.1.clone(),
            proxy_socket: None,
            workspace: None,
            identity: None,
            runtime: Default::default(),
        }),
        timeout_secs: None,
        host_network: false,
    };
    let (log_r, log_w) = std::io::pipe().unwrap();
    let stdio = Stdio {
        stdout: None,
        stderr: Some(log_w.into()),
        inherit: vec![
            control.into(),
            ssh.into(),
            devcroft::lifecycle::ssh_key_pipe(&host_key, &authorized).unwrap(),
        ],
        lifeline: None,
        report: None,
    };
    let agent = init::spawn(exe, &leaf, &spec, stdio).unwrap();

    let session = |script: &str| -> (Option<i32>, String) {
        let mut stream = UnixStream::connect(&control_path).unwrap();
        protocol::write_frame(
            &mut stream,
            &Frame::Spawn(SpawnRequest {
                cmd: "sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: dirs.0.to_string_lossy().into_owned(),
                env: Default::default(),
                unset_env: Vec::new(),
                temp_env: Vec::new(),
                pty: None,
            }),
        )
        .unwrap();
        let mut out = String::new();
        loop {
            match protocol::read_frame(&mut stream).unwrap() {
                Frame::SpawnOk { .. } => {}
                Frame::SpawnErr { message } => panic!("keeper refused to spawn: {message}"),
                Frame::Stdout(b) | Frame::Stderr(b) => out.push_str(&String::from_utf8_lossy(&b)),
                Frame::Exit(status) => return (status.code, out),
                _ => {}
            }
        }
    };

    let repo = env!("CARGO_MANIFEST_DIR");
    let (code, out) = session(&format!(
        "cat /proc/self/cgroup; \
         cat /proc/sys/kernel/hostname; \
         cat /proc/[0-9]*/comm | sort | uniq -c | tr -s ' ' | tr '\\n' ';'; echo; \
         test -e {repo}/Cargo.toml && echo REPO_VISIBLE; \
         echo from-a-session > marker; \
         exit 3"
    ));
    assert_eq!(code, Some(3), "{out}");
    let lines: Vec<&str> = out.lines().collect();
    // The session runs in the agent: its leaf, its hostname, its view.
    assert_eq!(lines[0], "0::/", "{out}");
    assert_eq!(lines[1], "agent", "{out}");
    // Its PID namespace holds the helper, the keeper and the session
    // (both `devcroft`), and nothing of the host.
    assert!(lines[2].contains("devcroft"), "{out}");
    for entry in lines[2].split(';').filter(|e| !e.trim().is_empty()) {
        let comm = entry.split_whitespace().last().unwrap();
        assert!(
            ["devcroft", "sh", "cat", "sort", "uniq", "tr"].contains(&comm),
            "a process that is not the agent's: {comm:?} in {out}"
        );
    }
    // The keeper binary's grant is `target/debug`, inside this repository,
    // so the repository's path exists in the view as that grant's parent
    // directories. Its contents do not.
    assert!(!out.contains("REPO_VISIBLE"), "{out}");
    assert_eq!(
        std::fs::read_to_string(dirs.0.join("marker")).unwrap(),
        "from-a-session\n"
    );

    // The keeper's SSH server answers on the other inherited socket.
    // A socket nobody serves still accepts into its backlog, so without a
    // timeout a missing server would hang this test rather than fail it.
    let ssh_stream = UnixStream::connect(&ssh_path).unwrap();
    ssh_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut banner = String::new();
    let _ = BufReader::new(ssh_stream).read_line(&mut banner);
    assert!(banner.starts_with("SSH-2.0-"), "{banner:?}");

    // Stopping the agent takes the keeper and its sessions with it.
    agent.signal(libc::SIGKILL).unwrap();
    agent.wait().unwrap();
    wait_until("the leaf is empty", || !leaf.populated().unwrap());
    assert!(UnixStream::connect(&control_path).is_err());
    drop(log_r);
}

/// Section 1's other half of "every cgroup fd is `O_CLOEXEC`", from the
/// agent side: a leaked fd is not the only way to a sibling's limits.
/// Agents run as the uid that owns every delegated file, so the sibling's
/// `memory.max` is writable by permission bits alone, and **only
/// reachability protects it**. Measured before this test existed: an agent
/// holding a leaked leaf fd set a sibling's `memory.max` to 1M through
/// `openat(fd, "../b/memory.max")`. Here the agent has no fd, and tries the
/// host path instead, on the host's root (the weaker mount strategy: with a
/// view, `/sys` is not there at all).
#[test]
fn an_agent_cannot_reach_a_siblings_limits_by_path() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "sibling");
    let leaf = node.leaf("a");
    let sibling = node.leaf("b");
    let limit = sibling.path().join("memory.max");
    let before = std::fs::read_to_string(&limit).expect("memory controller enabled in the leaf");
    let dirs = Dirs::new("sibling");
    let (code, out) = run(
        &leaf,
        &spec(
            &dirs,
            &format!(
                "echo 1048576 > {limit} 2>/dev/null; echo write=$?; \
                 cat {limit} >/dev/null 2>&1; echo read=$?; \
                 ls {dir} >/dev/null 2>&1; echo list=$?",
                limit = limit.display(),
                dir = sibling.path().display(),
            ),
        ),
    );
    assert_eq!(code, 0, "{out}");
    for probe in ["write", "read", "list"] {
        assert!(
            out.lines()
                .any(|l| l.starts_with(&format!("{probe}=")) && l != format!("{probe}=0")),
            "the agent could {probe} its sibling's cgroup: {out}"
        );
    }
    assert_eq!(std::fs::read_to_string(&limit).unwrap(), before);
    assert_eq!(leaf.kill().unwrap(), Teardown::Removed);
}

/// Run `spec` with a report file, returning the helper's exit code, how long
/// it took, and the report PID 1 wrote (if it wrote one).
fn run_reported(
    leaf: &Leaf,
    spec: &AgentSpec,
    report: &Path,
) -> (i32, Duration, Option<init::ExitReport>) {
    let began = Instant::now();
    let stdio = Stdio {
        stdout: None,
        stderr: None,
        inherit: Vec::new(),
        lifeline: None,
        report: Some(std::fs::File::create(report).unwrap().into()),
    };
    let agent = init::spawn(Path::new(env!("CARGO_BIN_EXE_devcroft")), leaf, spec, stdio).unwrap();
    let code = agent.wait().unwrap().code().unwrap();
    let took = began.elapsed();
    let written = std::fs::read(report).unwrap();
    (code, took, serde_json::from_slice(&written).ok())
}

/// A wall-clock limit, enforced by PID 1 because nothing else lives exactly
/// as long as the agent: fleet has no daemon to hold a timer. At the
/// deadline the command gets SIGTERM; one that ignores it is ended
/// `GRACE_PERIOD` later by PID 1's own exit, which kills the namespace.
/// Either way PID 1's report says so, from a file only PID 1 holds.
#[test]
fn a_deadline_ends_the_agent_and_pid_1_reports_it() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "deadline");
    let dirs = Dirs::new("deadline");
    let report = dirs.0.parent().unwrap().join("exit.json");

    // A command that honours SIGTERM ends at the deadline.
    let mut s = spec(&dirs, "sleep 30");
    s.timeout_secs = Some(1);
    let (code, took, ended) = run_reported(&node.leaf("term"), &s, &report);
    assert_eq!(code, 128 + libc::SIGTERM);
    assert!(took < Duration::from_secs(4), "took {took:?}");
    assert_eq!(
        ended,
        Some(init::ExitReport {
            code: 128 + libc::SIGTERM,
            timed_out: true
        })
    );

    // One that ignores it is ended after the grace period, by PID 1's exit.
    let mut s = spec(&dirs, "trap '' TERM; sleep 30; echo outlived");
    s.timeout_secs = Some(1);
    let (code, took, ended) = run_reported(&node.leaf("kill"), &s, &report);
    let grace = devcroft::lifecycle::GRACE_PERIOD;
    assert!(
        took >= grace && took < grace + Duration::from_secs(4),
        "took {took:?}"
    );
    assert_eq!(code, 128 + libc::SIGKILL);
    assert_eq!(ended.map(|e| e.timed_out), Some(true));

    // Without a deadline the report is the command's own exit, and the
    // command holds no descriptor for the report it cannot be allowed to
    // write.
    let s = spec(
        &dirs,
        // 3 only if no fd of the command's names the report.
        "n=$(for f in /proc/$$/fd/*; do readlink $f || :; done | grep -c exit.json); \
         exit $((3 + n))",
    );
    let (code, _, ended) = run_reported(&node.leaf("none"), &s, &report);
    assert_eq!(code, 3);
    assert_eq!(
        ended,
        Some(init::ExitReport {
            code: 3,
            timed_out: false
        })
    );
}

/// D2a's fixed path: with a workspace given, the agent sees it read-write
/// at `/workspace` and **not** at its host path, which is what makes the
/// path the same in every agent. Outside `/tmp` on purpose: the view's
/// `/tmp` is a private tmpfs, so a workspace under it would be invisible
/// at its host path whatever this did, and the test would pass vacuously.
#[test]
fn a_view_shows_the_workspace_at_slash_workspace_and_nowhere_else() {
    let Some(root) = capable_host() else { return };
    let node = Scratch::new(&root, "ws");
    let leaf = node.leaf("a");
    let dirs = Dirs::new("ws");
    let host = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&host);
    std::fs::create_dir_all(&host).unwrap();
    std::fs::write(host.join("from-host"), "seen\n").unwrap();

    let ws = Path::new(devcroft::fleet::mount::WORKSPACE);
    let mut s = spec(
        &dirs,
        &format!(
            "pwd; cat from-host; echo written > marker; \
             test -e {host} && echo HOST_PATH_VISIBLE; \
             grep -c ' {host} ' /proc/self/mountinfo",
            host = host.display()
        ),
    );
    s.cwd = Some(ws.to_path_buf());
    s.project_root = ws.to_path_buf();
    s.view = Some(View {
        root: dirs.1.clone(),
        proxy_socket: None,
        workspace: Some(host.clone()),
        identity: None,
        runtime: Default::default(),
    });
    let (code, out) = run(&leaf, &s);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.first(), Some(&"/workspace"), "{out}");
    assert_eq!(lines.get(1), Some(&"seen"), "{out}");
    assert!(!out.contains("HOST_PATH_VISIBLE"), "{out}");
    // grep -c exits 1 on no match, so the script's status is 1 here.
    assert_eq!((code, lines.last()), (1, Some(&"0")), "{out}");
    // Written through `/workspace`, landed in the host directory, as the
    // real user.
    assert_eq!(
        std::fs::read_to_string(host.join("marker")).unwrap(),
        "written\n"
    );
    let _ = std::fs::remove_dir_all(&host);
}
