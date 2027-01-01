//! The `devcroft` binary. Its only real entrypoint today is the hidden
//! `__keeper` mode `lifecycle::up` re-execs into via `nono wrap` (see
//! `up.rs`'s module docs) — the user-facing command surface the `cli`
//! spec describes (`init`, `up`, `down`, ...) is built incrementally as
//! each capability lands; task group 7 is where it gets polished with
//! real argument parsing and the error contract's exit codes.

use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixListener;
use std::sync::Arc;

use devcroft::keeper::{Keeper, LocalSessionBackend, Registry, SessionBackend};

fn main() {
    // `add-own-userland`: a link named after a runtime applet (`ls`, `env`,
    // ...) runs that applet and exits, before anything is parsed. Every
    // other basename — `devcroft` itself included — falls through, so the
    // command surface is unchanged and `devcroft ls` is still unknown.
    devcroft::runtime::applets::dispatch_argv0();
    let args: Vec<String> = std::env::args().collect();
    // `exclude-swift-from-standard-build` S1: a research build says, on
    // every command a person types, that it is not the product.
    #[cfg(feature = "research-swift-provider")]
    if !args.get(1).is_some_and(|c| c.starts_with("__")) {
        eprintln!(
            "devcroft: RESEARCH BUILD (research-swift-provider): this binary includes the native \
             macOS swift provider, which runs the host's shell and userland inside a sandbox; \
             it does not meet devcroft's contract and is not a release"
        );
    }
    match args.get(1).map(String::as_str) {
        Some("__keeper") => {
            let fd: RawFd = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .expect("__keeper requires a control-socket fd argument");
            let ssh_fd: RawFd = args
                .get(3)
                .and_then(|s| s.parse().ok())
                .expect("__keeper requires an ssh-socket fd argument");
            let keys_fd: Option<RawFd> = args.get(4).and_then(|s| s.parse().ok());
            keeper_main(fd, ssh_fd, keys_fd);
        }
        // Hidden, like `__keeper`: `doctor`'s listening-socket probe
        // re-execs into this so the irreversible restriction lands in a
        // throwaway child rather than in `doctor` itself.
        Some("__bind_probe") => std::process::exit(bind_probe_main(&args[2..])),
        // Hidden, same reasoning as `__bind_probe`: entering a network
        // namespace is irreversible for the process that does it, so the
        // probe runs in a child nobody minds losing.
        Some("__netns_probe") => std::process::exit(netns_probe_main(&args[2..])),
        // Hidden: does Landlock mediate connect() to a pathname unix
        // socket? Decides whether an isolated sandbox reaching the host
        // egress proxy over a UDS needs an explicit filesystem grant.
        Some("__uds_probe") => std::process::exit(uds_probe_main(&args[2..])),
        // Hidden: does devcroft's default CapabilitySet (IpcMode left at
        // its library default) actually deny connect() to an *abstract*
        // unix socket — the AF_UNIX half a mount view cannot close, since
        // an abstract socket has no filesystem path to remove
        // (`add-backend-capabilities` task 1.5). Evidence for the
        // `abstract-unix-sockets` matrix entry.
        Some("__abstract_socket_probe") => {
            std::process::exit(abstract_socket_probe_main(&args[2..]))
        }
        // Hidden: simulates one fleet agent binding a service port
        // inside its own namespace, for `tests/fleet_netns.rs`. Lives in
        // the real binary rather than the test so it enters a namespace
        // the same way production will — a test-only reimplementation
        // could drift from what devcroft actually does.
        Some("__netns_agent_sim") => std::process::exit(netns_agent_sim_main(&args[2..])),
        // Hidden, same reasoning as `__netns_probe`: entering a mount
        // namespace is irreversible for the process that does it.
        Some("__mount_probe") => std::process::exit(mount_probe_main(&args[2..])),
        Some("__pidns_probe") => std::process::exit(
            devcroft::fleet::mount::fresh_proc_in_a_new_pid_namespace()
                .is_err()
                .into(),
        ),
        // Hidden: fleet's init helper, PID 1 of an agent's namespaces
        // (`fleet::init`). The supervisor's clone3 execs straight into it.
        #[cfg(target_os = "linux")]
        Some(devcroft::fleet::init::SUBCOMMAND) => {
            std::process::exit(devcroft::fleet::init::helper_main())
        }
        // Hidden: proves a mount made inside a fresh, private-propagation
        // mount namespace does not leak to the host's own namespace, for
        // `tests/fleet_mount.rs`. Lives in the real binary rather than the
        // test for the same reason `__netns_agent_sim` does — a test-only
        // reimplementation could drift from what devcroft actually does.
        Some("__mount_isolation_sim") => std::process::exit(mount_isolation_sim_main(&args[2..])),
        // Hidden: live-verifies `fleet::mount::construct_view` against a
        // real project's compiled policy — not a unit test, since the
        // whole point is proving a real toolchain still works after
        // pivot_root, which nothing short of actually running it can show.
        Some("__mount_view_probe") => std::process::exit(mount_view_probe_main(&args[2..])),
        // Hidden: `crate::proxy::spawn` re-execs into this to run the
        // egress proxy (add-egress-proxy) as its own permanently
        // unsandboxed process — never `__keeper`'s. Not the user-facing
        // `proxy` command above, which is the unrelated SSH
        // `ProxyCommand` handler; the two share nothing but a word.
        Some("__egress_proxy") => {
            let fd: RawFd = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .expect("__egress_proxy requires a port-report fd argument");
            let unix_fd: RawFd = args
                .get(3)
                .and_then(|s| s.parse().ok())
                .expect("__egress_proxy requires a unix listener fd argument");
            egress_proxy_main(fd, unix_fd);
        }
        // Hidden: a fleet agent's host-side port mapping. Accepts on the
        // allocated host port (the inherited listener) and relays each
        // connection to the agent's ingress socket, which its keeper
        // bridges to the service inside the agent's namespace.
        // Hidden: the activation hook's wrapper runs this to report the
        // environment the script left exported, NUL-separated, to the
        // keeper (`lifecycle::hooks::ActivationCapture`).
        Some("__env0") => {
            use std::io::Write;
            use std::os::unix::ffi::OsStrExt;
            let mut out = std::io::stdout().lock();
            for (k, v) in std::env::vars_os() {
                let _ = out.write_all(k.as_bytes());
                let _ = out.write_all(b"=");
                let _ = out.write_all(v.as_bytes());
                let _ = out.write_all(b"\0");
            }
            let _ = out.flush();
            std::process::exit(0);
        }
        Some("__provision") => provision_main(),
        Some(devcroft::lifecycle::MATERIALIZE_ENTRY) => materialize_main(),
        // Hidden: holds one fleet task's keeper session and records how it
        // ended (`fleet::task`).
        #[cfg(target_os = "linux")]
        Some("__task") => {
            let (Some(socket), Some(dir), Some(id)) = (args.get(2), args.get(3), args.get(4))
            else {
                eprintln!("devcroft __task: usage: __task <control socket> <agent dir> <task>");
                std::process::exit(2);
            };
            std::process::exit(devcroft::fleet::task::run(
                std::path::Path::new(socket),
                std::path::Path::new(dir),
                id,
            ));
        }
        Some("agent") => std::process::exit(cli_agent(&args[2..])),
        Some("__ingress") => {
            let fd: RawFd = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .expect("__ingress requires a listener fd argument");
            let socket = args
                .get(3)
                .expect("__ingress requires an ingress socket path");
            // Its host port is released the moment its agent is gone.
            #[cfg(target_os = "linux")]
            devcroft::fleet::lifeline::watch();
            // SAFETY: the supervisor bound this listener and cleared its
            // CLOEXEC for this process alone.
            let listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
            devcroft::proxy::server::relay_to_host_proxy(
                listener,
                std::path::PathBuf::from(socket),
            );
            std::process::exit(0);
        }
        Some("exec") => std::process::exit(cli_exec(&args[2..])),
        Some("shell") => std::process::exit(cli_shell(&args[2..])),
        Some("proxy") => std::process::exit(cli_proxy(&args[2..])),
        Some("ssh-config") => std::process::exit(cli_ssh_config(&args[2..])),
        Some("init") => std::process::exit(cli_init(&args[2..])),
        Some("trust") => std::process::exit(cli_trust(&args[2..])),
        Some("doctor") => std::process::exit(cli_doctor()),
        Some("up") => std::process::exit(cli_up(&args[2..])),
        Some("down") => std::process::exit(cli_down(&args[2..])),
        Some("rm") => std::process::exit(cli_rm(&args[2..])),
        Some("status") => std::process::exit(cli_status(&args[2..])),
        Some("logs") => std::process::exit(cli_logs(&args[2..])),
        Some("ps") => std::process::exit(cli_ps()),
        Some("fleet") => std::process::exit(cli_fleet(&args[2..])),
        Some("ssh") => std::process::exit(cli_ssh(&args[2..])),
        Some("runtime") => std::process::exit(cli_runtime(&args[2..])),
        Some("policy") => std::process::exit(cli_policy(&args[2..])),
        Some("why") => std::process::exit(cli_why(&args[2..])),
        Some("help") | Some("--help") | Some("-h") => {
            println!("{USAGE}");
            std::process::exit(0);
        }
        Some("--version") | Some("-V") => {
            println!("devcroft {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        None => {
            // Usage on stderr and exit 2, where an explicit `help` gets
            // stdout and 0: one is a user asking a question and the other
            // is a malformed invocation, and a script that pipes this
            // should be able to tell them apart. Exit 2 is the error
            // contract's usage code (CLAUDE.md).
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
        Some(other) => {
            eprintln!("devcroft: unknown command {other:?}\n\n{USAGE}");
            std::process::exit(2);
        }
    }
}

/// The top-level usage text.
///
/// It exists because `src/lib.rs` tells readers to depend on "the
/// `devcroft` binary and its documented command surface (`devcroft
/// --help`, and the README)" — and until the first release audit ran the
/// packaged binary, `devcroft --help` answered `unknown command "--help"`.
/// The old fallback also pointed a user of a published binary at "the cli
/// spec", which ships in the repository and not in the crate.
///
/// Hidden `__`-prefixed modes are deliberately absent: they are re-exec
/// targets for devcroft's own internals, not commands anyone types.
const USAGE: &str = "\
devcroft — isolated, reproducible development environments, each reachable over SSH

usage: devcroft <command> [args...]

sandboxes
  init [--force] [--print]    write (or preview with --print) a devcroft.toml for this project
      [--agent claude-code]     (also the hook telling the agent when the policy refused it)
  up [name] [--name <n>]      build the environment, apply the policy, start the sandbox
      [--plan]                  (--plan previews statically without writes or provider runs;
      [--tools <dir>]            --name gives this project root its own sandbox;
      [--recreate]               --tools adds your own tooling layer's PATH;
      [--agent <recipe>]         --agent*/--no-agent choose or upgrade the agent;
      [--agent-auth <mode>]
      [--no-agent]
      [--agent-from-config]
      [--agent-upgrade]
      [--drop-auth-state]
      [--vm]                     --vm uses opt-in macOS ARM64 microVM runtime; process tier
      [--vm-manifest <path>]     remains default)
  down [name]                 stop a sandbox, keeping its state
  rm [name] [--yes]           stop a sandbox and delete its state
  trust [--sandbox <name>]    approve the exact devcroft.toml bytes for this checkout
      [--revoke]              (non-interactively requires --yes --sha256 <hex>)
      [--yes] [--sha256 <h>]

runtime (opt-in VM & user grants)
  runtime status              show host microVM qualification and default tier
  runtime list                list user-owned native and trusted-editor grants
  runtime grant [--yes]       accept this project's VM egress hosts and [env] forward
      [--project <dir>]         names, for this revision of devcroft.toml
  runtime grant-native        authorize native process-tier execution for a project
      [--project <dir>]
  runtime grant-trusted-editor  allow Remote-SSH ssh-config for a VM project
      [--project <dir>]
  runtime export-disk [name]  export a stopped VM's private disk with SHA-256 verification
      --out <path>

running things
  exec [name] -- <cmd>        run one command inside a sandbox
  shell [name]                open an interactive shell inside a sandbox

inspecting
  status [name] [--json]      whether a sandbox is up, and since when (--json emits v1 DTO;
      [--next] [--wait]         --next lists target-valid next steps; --wait waits on service
      [--timeout <secs>]        readiness, distinguishing ready vs started_no_probe)
  logs [name] [--tail N]      the keeper's log (--service <svc> filters one service;
      [--service <service>]     --follow / -f streams appended lines)
      [--follow]
  ps                          every sandbox on this host, and which need attention
  policy --render [name]      the compiled profile, every rule with its origin
  policy --diff [name]        diff recorded generation runtime policy vs current manifest
  why --path P --op <mode>    whether one operation is allowed, and which rule decides
  why --host <domain>         the same question for an outbound host
      [--provisioning]          (asked of the provider's activation script, not a session)
  why --env <NAME>            why a variable is or is not in the sandbox
      [--recorded]              (inspect recorded generation origins only, never values)
  why --exec <CMD>            calculated provenance for a utility or absolute path
  doctor                      check this host for what devcroft needs

fleet (Linux; experimental)
  fleet up --agents N         start N agents, each on its own clone of this project
      [--cgroup-root P]         (a delegated cgroup v2 subtree; or DEVCROFT_FLEET_CGROUP_ROOT)
      [--host-root]             (keep the host's root instead of a minimal view)
      [--memory 4G] [--pids N]  (each agent's limits; pids default 4096, at least 64;
                                 --cpu-weight/--io-weight 1-10000)
      [--cpu-weight W] [--io-weight W]
      [--fleet-memory 16G]      (the whole fleet's limits, every agent and helper
      [--fleet-pids N]           together; kept for the fleet's next `up`; by
                                 default 3/4 of memory and pid_max, CPUs - 1)
      [--fleet-cpus 4]
      [-- <command>]            (run it in each new agent as its first task)
  fleet run <id> -- <command> run a task in an agent; one at a time
  fleet ls                    every agent: state, memory, CPU, host ports, task,
                                attention, workspace
  fleet inspect <id>          one agent's record, and why it died if it did
  fleet stop <id>             stop one agent, keeping its workspace
  fleet rm <id> | --all       remove stopped agents and their clones (--yes
      [--yes]                   non-interactively); --all stops them first

inside an agent or sandbox
  agent attention <message>   flag that a human is needed (--clear to unflag)
  agent progress <message>    say what it is doing now
  agent done|failed [message] claim how its task went (shown as the agent's claim)
  agent hook claude-code      the hook `init --agent` wires; reads Claude Code's JSON

agents (host)
  agent list                  list agent recipes, platforms, auth modes, qualification and pins
  agent install <recipe>      download, verify and pin an agent package
      [--version <v>]
  agent uninstall <recipe>    remove an agent install pin and sweep unreferenced objects
      [--version <v>]
  agent run [<recipe>]        run the selected agent inside the project sandbox
      [--sandbox <name>]
  agent acp [<recipe>]        attach an editor's ACP client to the agent in a running
      [--sandbox <name>]      sandbox; starts nothing
      [--print-config [zed]]  print the editor configuration that runs it

ssh
  ssh [name]                  connect over the sandbox's own SSH server
  ssh-config [--write] [name] emit (or install) ~/.ssh/config (name required for VM instances)
  proxy <name>.devcroft       ProxyCommand handler; not typed directly

  help                        this text
  --version                   print the version

Misusing a command prints that command's own usage line, which carries
the flags this summary leaves out. Full documentation:
https://github.com/dragosv/devcroft";

/// `devcroft exec [--no-up] [name] -- <cmd> [args...]` (task 5.1, plus
/// auto-up from task 5.3). Returns the process exit code directly,
/// matching the exec spec's "returns the command's exit code as its
/// own" — the child's exit status is passed through as-is and
/// deliberately does not follow CLAUDE.md's 0-5 layered contract, which
/// is for devcroft's own failures, not what it's asked to run.
fn cli_exec(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft exec: usage: devcroft exec [--no-up] [name] -- <cmd> [args...]";

    let Some(sep) = args.iter().position(|a| a == "--") else {
        eprintln!("{USAGE}");
        return 2;
    };
    let (name_args, rest) = args.split_at(sep);
    let command_args = &rest[1..];
    // `--no-up` only counts ahead of `--`: the exec spec's own command
    // could legitimately want to pass that literal string to whatever
    // it's running (`exec -- mytool --no-up`), so only the devcroft-level
    // arguments before the separator are ever inspected for it.
    let no_up = name_args.iter().any(|a| a == "--no-up");
    let name_args: Vec<&String> = name_args.iter().filter(|a| *a != "--no-up").collect();
    if name_args.len() > 1 {
        eprintln!("{USAGE}");
        return 2;
    }
    let Some((cmd, cmd_rest)) = command_args.split_first() else {
        eprintln!("devcroft exec: no command given after `--`");
        return 2;
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft exec: cannot determine current directory: {e}");
            return 1;
        }
    };

    let sandbox_name = match name_args.first() {
        Some(name) => (*name).clone(),
        None => match resolve_sandbox_name(&cwd) {
            Ok(name) => name,
            Err(msg) => {
                eprintln!("devcroft exec: {msg}");
                return 2;
            }
        },
    };

    match devcroft::vm::load_vm_instance(&sandbox_name) {
        Ok(Some(vm)) => {
            if !vm
                .state
                .host_process
                .as_ref()
                .is_some_and(devcroft::vm::is_owned_helper_alive)
            {
                eprintln!(
                    "devcroft exec: VM sandbox '{sandbox_name}' is not running; run `devcroft up --vm` first"
                );
                return 5;
            }
            if let Err(code) = check_vm_attach(&vm, "exec") {
                return code;
            }
            let req = devcroft::exec::ExecRequest {
                cmd: cmd.clone(),
                args: cmd_rest.to_vec(),
                cwd: devcroft::vm::map_guest_cwd(&vm.meta, &cwd),
            };
            let session_env = devcroft::vm::vm_session_env(&vm);
            return match devcroft::exec::exec_on_socket_with_env(
                &vm.keeper_socket(),
                &req,
                session_env,
            ) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("devcroft exec: {e}");
                    5
                }
            };
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("devcroft exec: {e}");
            return e.exit_code();
        }
    }

    if !no_up && let Err((msg, code)) = maybe_auto_up(&sandbox_name, &cwd) {
        eprintln!("devcroft exec: {msg}");
        return code;
    }
    if let Err((msg, code)) = check_attach_if_healthy(&sandbox_name, &cwd) {
        eprintln!("devcroft exec: {msg}");
        return code;
    }

    // No path remapping between host and sandbox (design.md decision 5:
    // MVP is access-restricted, not namespace-isolated) — the real host
    // cwd is already the right path inside the sandbox too, which is
    // exactly the exec spec's "Working directory mapping" scenario.
    let req = devcroft::exec::ExecRequest {
        cmd: cmd.clone(),
        args: cmd_rest.to_vec(),
        cwd: cwd.to_string_lossy().into_owned(),
    };

    match devcroft::exec::exec(&sandbox_name, &req) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("devcroft exec: {e}");
            5 // keeper/connection layer, per CLAUDE.md's error contract
        }
    }
}

/// `devcroft shell [--no-up] [name]` (task 5.2, plus auto-up from task
/// 5.3).
fn cli_shell(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft shell: usage: devcroft shell [--no-up] [name]";
    let no_up = args.iter().any(|a| a == "--no-up");
    let name_args: Vec<&String> = args.iter().filter(|a| *a != "--no-up").collect();
    if name_args.len() > 1 {
        eprintln!("{USAGE}");
        return 2;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft shell: cannot determine current directory: {e}");
            return 1;
        }
    };

    let sandbox_name = match name_args.first() {
        Some(name) => (*name).clone(),
        None => match resolve_sandbox_name(&cwd) {
            Ok(name) => name,
            Err(msg) => {
                eprintln!("devcroft shell: {msg}");
                return 2;
            }
        },
    };

    match devcroft::vm::load_vm_instance(&sandbox_name) {
        Ok(Some(vm)) => {
            if !vm
                .state
                .host_process
                .as_ref()
                .is_some_and(devcroft::vm::is_owned_helper_alive)
            {
                eprintln!(
                    "devcroft shell: VM sandbox '{sandbox_name}' is not running; run `devcroft up --vm` first"
                );
                return 5;
            }
            if let Err(code) = check_vm_attach(&vm, "shell") {
                return code;
            }
            let req = devcroft::exec::ShellRequest {
                cwd: devcroft::vm::map_guest_cwd(&vm.meta, &cwd),
            };
            let session_env = devcroft::vm::vm_session_env(&vm);
            return match devcroft::exec::shell_on_socket_with_env(
                &vm.keeper_socket(),
                &req,
                session_env,
                vm.meta.shell.as_deref(),
            ) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("devcroft shell: {e}");
                    5
                }
            };
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("devcroft shell: {e}");
            return e.exit_code();
        }
    }

    if !no_up && let Err((msg, code)) = maybe_auto_up(&sandbox_name, &cwd) {
        eprintln!("devcroft shell: {msg}");
        return code;
    }
    if let Err((msg, code)) = check_attach_if_healthy(&sandbox_name, &cwd) {
        eprintln!("devcroft shell: {msg}");
        return code;
    }

    let req = devcroft::exec::ShellRequest {
        cwd: cwd.to_string_lossy().into_owned(),
    };

    match devcroft::exec::shell(&sandbox_name, &req) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("devcroft shell: {e}");
            5 // keeper/connection layer, per CLAUDE.md's error contract
        }
    }
}

/// `devcroft proxy [--no-up] <name>.devcroft` (ssh spec's "ProxyCommand
/// bridging" requirement, task 6.2): parses the sandbox name out of the
/// host argument, auto-ups the same way `exec`/`shell` do (unless
/// `--no-up`), then bridges this process's stdio to that sandbox's ssh
/// socket. Invoked by a real ssh client via the `ssh-config` block's
/// `ProxyCommand`, never directly by a user.
fn cli_proxy(args: &[String]) -> i32 {
    const USAGE: &str =
        "devcroft proxy: usage: devcroft proxy [--no-up] <name>.devcroft | <agent>.<name>.devcroft";
    let no_up = args.iter().any(|a| a == "--no-up");
    let host_args: Vec<&String> = args.iter().filter(|a| *a != "--no-up").collect();
    let &[host] = host_args.as_slice() else {
        eprintln!("{USAGE}");
        return 2;
    };

    // `<agent>.<name>.devcroft`: one agent of a fleet, reached on its own
    // SSH socket, and never auto-started.
    match devcroft::ssh::fleet_agent_from_host(host) {
        Ok(None) => {}
        Ok(Some((id, fleet))) => {
            if let Err(e) = ensure_client_keypair() {
                eprintln!("devcroft proxy: {e}");
                return 3;
            }
            #[cfg(target_os = "linux")]
            return match devcroft::ssh::proxy_fleet_agent(fleet, id) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("devcroft proxy: {e}");
                    5
                }
            };
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (id, fleet);
                eprintln!(
                    "devcroft proxy: backend: fleet is Linux-only; on macOS, run devcroft \
                     inside a Linux VM"
                );
                return 4;
            }
        }
        Err(msg) => {
            eprintln!("devcroft proxy: {msg}");
            return 2;
        }
    }
    let sandbox_name = match devcroft::ssh::sandbox_name_from_host(host) {
        Ok(name) => name.to_string(),
        Err(msg) => {
            eprintln!("devcroft proxy: {msg}");
            return 2;
        }
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft proxy: cannot determine current directory: {e}");
            return 1;
        }
    };

    // VM instances keep their own per-instance SSH host key and authorized key,
    // so route directly to `vm.ssh_socket()` without running native keygen/auto-up.
    match devcroft::vm::load_vm_instance(&sandbox_name) {
        Ok(Some(vm)) => {
            if !vm
                .state
                .host_process
                .as_ref()
                .is_some_and(devcroft::vm::is_owned_helper_alive)
            {
                eprintln!(
                    "devcroft proxy: VM sandbox '{sandbox_name}' is not running; run `devcroft up --vm` first"
                );
                return 5;
            }
            if let Err(code) = check_vm_attach(&vm, "proxy") {
                return code;
            }
            return match devcroft::ssh::proxy_socket(&vm.ssh_socket()) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("devcroft proxy: {e}");
                    5
                }
            };
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("devcroft proxy: {e}");
            return e.exit_code();
        }
    }

    // ssh spec's key-management requirement: any ssh-related command
    // ensures the client keypair exists before proceeding, so the real
    // ssh client on the other end of stdio finds its `IdentityFile` in
    // place by the time it gets to authentication.
    if let Err(e) = ensure_client_keypair() {
        eprintln!("devcroft proxy: {e}");
        return 3;
    }

    if !no_up && let Err((msg, code)) = maybe_auto_up(&sandbox_name, &cwd) {
        eprintln!("devcroft proxy: {msg}");
        return code;
    }
    if let Err((msg, code)) = check_attach_if_healthy(&sandbox_name, &cwd) {
        eprintln!("devcroft proxy: {msg}");
        return code;
    }

    match devcroft::ssh::proxy(&sandbox_name) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("devcroft proxy: {e}");
            5 // keeper/connection layer, per CLAUDE.md's error contract
        }
    }
}

/// `devcroft ssh-config [--write] [name]` (ssh spec's "ssh-config emission"
/// requirement, task 6.2): prints design.md decision 3's wildcard `Host
/// *.devcroft` block for native sandboxes, or gates VM instance blocks behind
/// `trusted_editor` user grants.
fn cli_ssh_config(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft ssh-config: usage: devcroft ssh-config [--write] [name]";
    let mut write = false;
    let mut name: Option<String> = None;
    for a in args {
        if a == "--write" {
            write = true;
        } else if a.starts_with('-') {
            eprintln!("{USAGE}");
            return 2;
        } else if name.is_none() {
            if !devcroft::config::is_valid_name(a) {
                eprintln!(
                    "devcroft ssh-config: '{a}' is not a valid sandbox name \
                     ([a-z0-9][a-z0-9-]{{0,31}})"
                );
                return 2;
            }
            name = Some(a.clone());
        } else {
            eprintln!("{USAGE}");
            return 2;
        }
    }

    if let Some(sandbox_name) = name {
        return cli_vm_ssh_config(&sandbox_name, write);
    }

    let (private_path, public_path) = match devcroft::lifecycle::client_key_paths() {
        Ok(paths) => paths,
        Err(e) => {
            eprintln!("devcroft ssh-config: resolving client key path: {e}");
            return 1;
        }
    };
    let identity_file = private_path.to_string_lossy().into_owned();

    match mode {
        Mode::Print => {
            if let Err(e) = ensure_client_keypair() {
                eprintln!("devcroft ssh-config: {e}");
                return 3;
            }
            print!("{}", devcroft::ssh::render_ssh_config(&identity_file));
            0
        }
        Mode::Diff => {
            let config_path = match ssh_config_path() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("devcroft ssh-config: {e}");
                    return 1;
                }
            };
            let plan = match devcroft::ssh::plan_ssh_config(&config_path, &identity_file) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("devcroft ssh-config: {e}");
                    return e.exit_code();
                }
            };
            if !private_path.exists() || !public_path.exists() {
                eprintln!(
                    "devcroft ssh-config: note: client keypair does not exist yet at {} \
                     (preview only; keys are generated by `--write`)",
                    private_path.display()
                );
            }
            print!("{}", plan.render_diff(&config_path));
            0
        }
        Mode::Write => {
            let config_path = match ssh_config_path() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("devcroft ssh-config: {e}");
                    return 1;
                }
            };
            // Validate existing ~/.ssh/config before generating keys or
            // modifying anything (`add-ux-diagnostics-phase2` D1).
            if let Err(e) = devcroft::ssh::plan_ssh_config(&config_path, &identity_file) {
                eprintln!("devcroft ssh-config: {e}");
                return e.exit_code();
            }
            if let Err(e) = ensure_client_keypair() {
                eprintln!("devcroft ssh-config: {e}");
                return 3;
            }
            if let Err(e) = devcroft::ssh::write_ssh_config(&config_path, &identity_file) {
                eprintln!(
                    "devcroft ssh-config: writing {}: {e}",
                    config_path.display()
                );
                return e.exit_code();
            }
            println!(
                "devcroft: wrote the devcroft block to {}",
                config_path.display()
            );
            0
        }
    }
}

fn cli_vm_ssh_config(sandbox_name: &str, write: bool) -> i32 {
    let vm = match devcroft::vm::load_vm_instance(sandbox_name) {
        Ok(Some(vm)) => vm,
        Ok(None) => {
            eprintln!(
                "devcroft ssh-config: '{sandbox_name}' is not a VM instance; run `devcroft ssh-config{}` without a name for native *.devcroft",
                if write { " --write" } else { "" }
            );
            return 2;
        }
        Err(e) => {
            eprintln!("devcroft ssh-config: {e}");
            return e.exit_code();
        }
    };
    let project = match devcroft::vm::ProjectIdentity::from_root(&vm.meta.project_root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("devcroft ssh-config: {e}");
            return i32::from(e.layer().exit_code());
        }
    };
    let grants = match devcroft::vm::RuntimeGrantStore::load() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("devcroft ssh-config: {e}");
            return i32::from(e.layer().exit_code());
        }
    };
    let devcroft_bin = std::env::current_exe().unwrap_or_else(|_| "devcroft".into());
    let proxy_command = format!("{} proxy --no-up %n", devcroft_bin.display());
    match devcroft::vm::ssh_config_for_vm_instance(
        sandbox_name,
        &project,
        &grants,
        &proxy_command,
        &vm.meta.ssh_identity_file,
        &vm.meta.ssh_known_hosts,
    ) {
        devcroft::vm::VmSshConfigOutcome::Omitted {
            reason,
            guest_served_editor_hint,
            grant_hint,
        } => {
            eprintln!("devcroft ssh-config: {reason}");
            eprintln!("devcroft ssh-config: {guest_served_editor_hint}");
            eprintln!("devcroft ssh-config: or authorize Remote-SSH via `{grant_hint}`");
            if write { 2 } else { 0 }
        }
        devcroft::vm::VmSshConfigOutcome::Emitted(block) => {
            if !write {
                print!("{block}");
                return 0;
            }
            let config_path = match ssh_config_path() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("devcroft ssh-config: {e}");
                    return 1;
                }
            };
            if let Err(e) =
                devcroft::vm::write_vm_ssh_config_section(&config_path, sandbox_name, &block)
            {
                eprintln!(
                    "devcroft ssh-config: writing {}: {e}",
                    config_path.display()
                );
                return 1;
            }
            println!(
                "devcroft: wrote VM ssh-config block for '{sandbox_name}' to {}",
                config_path.display()
            );
            0
        }
    }
}

fn ssh_config_path() -> Result<std::path::PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(std::path::PathBuf::from(home).join(".ssh/config"))
}

/// The ssh spec's "First run generates keys" scenario: any ssh-related
/// command (`proxy`, `ssh-config`) ensures the client keypair exists
/// before proceeding, rather than each having its own copy of this check.
fn ensure_client_keypair() -> Result<(), String> {
    let (private_path, public_path) = devcroft::lifecycle::client_key_paths()
        .map_err(|e| format!("resolving client key path: {e}"))?;
    devcroft::ssh::ensure_client_keypair(&private_path, &public_path)
        .map_err(|e| format!("ensuring ssh client keypair: {e}"))?;
    Ok(())
}

/// `init`'s default name is the directory slug alone, so two unrelated
/// projects that happen to share a leaf directory name (`~/proiect-A/api`,
/// `~/proiect-B/api`) would otherwise collide on the same state dir and
/// control socket (`StatePaths::new` derives both from the name alone).
/// Only disambiguates on a *real* collision — state already exists for
/// `base` and belongs to a different project root — so the common case (one
/// project, or re-running `init` in the same one) keeps the plain slug.
/// A project that has never been `up` yet leaves no meta to check against;
/// that residual race is intentionally left to the operator (pick an
/// explicit `[sandbox].name`), not solved by scanning every sandbox's state
/// on every `init`.
fn disambiguate_name(base: &str, project_root: &std::path::Path) -> String {
    let Ok(paths) = devcroft::lifecycle::StatePaths::new(base) else {
        return base.to_string();
    };
    let Ok(Some(meta)) = devcroft::lifecycle::read_meta(&paths.meta) else {
        return base.to_string();
    };
    if meta.project_root == project_root.to_string_lossy() {
        return base.to_string();
    }

    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    project_root.hash(&mut hasher);
    let suffix = format!("{:06x}", hasher.finish() & 0xffffff);

    let mut trimmed = base;
    while trimmed.len() > 32 - 1 - suffix.len() {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let trimmed = trimmed.trim_end_matches('-');
    format!("{trimmed}-{suffix}")
}

/// `devcroft init [--force]` (cli spec's "init" requirement, task 7.1):
/// detects an existing flox environment or a single-ecosystem toolchain
/// pin, generates a minimal `devcroft.toml`, and never overwrites an
/// existing one without `--force`.
/// Adds `.devcroft/` to the project's `.gitignore`, since `up` writes the
/// service supervisor's generated config, log, and unix socket there.
///
/// It has to be the project root — the state dir is baseline-denied to
/// the sandbox and `/tmp` is write-but-not-read under the baseline, so
/// it is the only place process-compose can both read its config and
/// bind its socket (`services::ARTIFACT_DIR`). That makes devcroft the
/// one writing untracked files into the user's working tree, and
/// therefore the one responsible for not leaving `git status` dirty —
/// which matters most in exactly the worktree-heavy fan-out flow
/// `add-agent-workload` targets, where it would be dirty in every one.
///
/// Best-effort and never fatal: appends only if not already covered, and
/// creates the file only when the project is a git repository, so this
/// never invents a `.gitignore` in a directory git does not track.
fn ignore_artifact_dir(project_root: &std::path::Path) {
    let entry = format!("{}/", devcroft::services::ARTIFACT_DIR);
    let gitignore = project_root.join(".gitignore");
    let existing = std::fs::read_to_string(&gitignore).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == entry) {
        return;
    }
    if existing.is_empty() && !project_root.join(".git").exists() {
        return;
    }

    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str("\n# devcroft's generated service config, log, and supervisor socket\n");
    next.push_str(&entry);
    next.push('\n');

    if std::fs::write(&gitignore, next).is_ok() {
        println!("devcroft: added {entry} to {}", gitignore.display());
    }
}

struct ClaudeHookPlan {
    script_path: std::path::PathBuf,
    settings_path: std::path::PathBuf,
    settings_update: Option<String>,
}

struct InitPlan {
    manifest_path: std::path::PathBuf,
    manifest_toml: String,
    notes: Vec<String>,
    claude_hook: Option<ClaudeHookPlan>,
}

/// Pure, read-only planner for `init --agent claude-code`: validates
/// `.claude/settings.json` (if present) without writing any files.
fn plan_claude_code_hook(project_root: &std::path::Path) -> Result<ClaudeHookPlan, (String, i32)> {
    use devcroft::agent_hook::{CLAUDE_CODE_SCRIPT, claude_code_settings};
    let settings_path = project_root.join(".claude/settings.json");
    let existing = match std::fs::read_to_string(&settings_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err((
                format!("devcroft init: reading {}: {e}", settings_path.display()),
                1,
            ));
        }
    };
    let settings_update = match claude_code_settings(existing.as_deref()) {
        Ok(s) => s,
        Err(why) => {
            return Err((
                format!(
                    "devcroft init: config: {} is {why}; left as it is, and no hook written",
                    settings_path.display()
                ),
                2,
            ));
        }
    };
    Ok(ClaudeHookPlan {
        script_path: project_root.join(CLAUDE_CODE_SCRIPT),
        settings_path,
        settings_update,
    })
}

fn cli_init(args: &[String]) -> i32 {
    const USAGE: &str =
        "devcroft init: usage: devcroft init [--force] [--print] [--agent claude-code]";
    let mut force = false;
    let mut print_only = false;
    let mut agent: Option<&str> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--force" => force = true,
            "--print" => print_only = true,
            "--agent" => match it.next() {
                Some(name) => agent = Some(name),
                None => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            },
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }
    if let Some(name) = agent
        && name != "claude-code"
    {
        // Per agent by necessity (`devcroft::agent_hook`): each has its own
        // hook system, and only one is wired so far.
        eprintln!(
            "devcroft init: config: --agent {name:?} is not yet supported; the denial hook \
             is wired for claude-code only"
        );
        return 2;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft init: cannot determine current directory: {e}");
            return 1;
        }
    };

    if print_only {
        let plan = match plan_init(&cwd, agent) {
            Ok(p) => p,
            Err((msg, code)) => {
                eprintln!("{msg}");
                return code;
            }
        };
        print!("{}", plan.manifest_toml);
        if plan.manifest_path.exists() {
            eprintln!(
                "devcroft init: preview only; existing {} left untouched",
                plan.manifest_path.display()
            );
        }
        for note in &plan.notes {
            eprintln!("{note}");
        }
        if let Some(hook) = &plan.claude_hook {
            eprintln!(
                "devcroft init: preview only; `--agent claude-code` would write {} and {}",
                hook.script_path.display(),
                match &hook.settings_update {
                    Some(_) => format!("update {}", hook.settings_path.display()),
                    None => format!(
                        "leave {} unchanged (hook already present)",
                        hook.settings_path.display()
                    ),
                }
            );
        }
        return 0;
    }

    let manifest_path = cwd.join(devcroft::config::MANIFEST_FILE_NAME);
    // The agent's hook alone, for a project that already has a manifest.
    if manifest_path.exists() && !force && agent.is_some() {
        return init_claude_code_hook(&cwd);
    }
    if manifest_path.exists() && !force {
        eprintln!(
            "devcroft init: {} already exists; use --force to overwrite",
            manifest_path.display()
        );
        return 2;
    }

    let plan = match plan_init(&cwd, None) {
        Ok(p) => p,
        Err((msg, code)) => {
            eprintln!("{msg}");
            return code;
        }
    };

    if let Err(e) = std::fs::write(&plan.manifest_path, &plan.manifest_toml) {
        eprintln!(
            "devcroft init: writing {}: {e}",
            plan.manifest_path.display()
        );
        return 1;
    }
    println!("devcroft: wrote {}", plan.manifest_path.display());
    ignore_artifact_dir(&cwd);
    for note in &plan.notes {
        println!("{note}");
    }
    match agent {
        Some(_) => init_claude_code_hook(&cwd),
        None => 0,
    }
}

/// Pure, read-only manifest generator shared by `devcroft init` and
/// `devcroft init --print` (`add-ux-diagnostics` D3). Performs zero
/// filesystem writes.
fn plan_init(cwd: &std::path::Path, agent: Option<&str>) -> Result<InitPlan, (String, i32)> {
    let manifest_path = cwd.join(devcroft::config::MANIFEST_FILE_NAME);
    let claude_hook = match agent {
        Some("claude-code") => Some(plan_claude_code_hook(cwd)?),
        _ => None,
    };

    let dir_name = cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sandbox".to_string());
    let base_name = devcroft::config::slugify(&dir_name);
    let name = disambiguate_name(&base_name, cwd);

    // cli spec's init scenarios: flox, then devbox, then devenv, then a
    // bare flake — a deterministic tiebreak, not a judgement that the
    // losers are derived artifacts (an earlier draft justified ranking
    // devbox above a flake by claiming a root flake.nix in a devbox
    // project is usually generated from devbox.json; devbox writes its
    // generated flake under .devbox/gen/flake/, never to the project
    // root, so that reasoning is false and is not restated — only the
    // ordering survives). devenv is the same case, measured for 2.2.2:
    // it generates no root flake.nix at all, keeping its evaluation
    // artifacts under .devenv/, so a root flake beside a devenv.nix was
    // authored deliberately. Any one of the four supersedes advice about
    // a toolchain pin it would otherwise just be a fallback for.
    //
    // mise ranks after every closure provider for the same reason: it is
    // artifact tier, and a project that has a closure environment keeps it.
    //
    // A standard build never selects `swift`: the native provider is a
    // research build's only (`exclude-swift-from-standard-build`), and a
    // bare Package.swift keeps `flox` with advice below. In a research
    // build, **`swift` ranks last among the six, and the ordering is the
    // whole of the care taken here.** It is the one provider devcroft ships
    // that fails the qualification test (`docs/decisions.md` §1), so a
    // project that has *any* closure environment keeps it: a Swift
    // package with a `.flox/` beside it still gets `flox`. Only a project
    // with nothing else gets `swift`, where the alternative is not a
    // better provider but no working `devcroft init` at all.
    //
    // Selecting it is a real trade and `init` says so rather than writing
    // the line quietly — see the advice branch below, which names both
    // costs (host-linked toolchain, and `up` running `Package.swift`) at
    // the moment the manifest is generated.
    let has_flox = cwd.join(".flox").is_dir();
    let has_devbox = cwd.join("devbox.json").is_file();
    let has_devenv = cwd.join("devenv.nix").is_file();
    let has_flake = cwd.join("flake.nix").is_file();
    let has_mise = cwd.join("mise.toml").is_file() || cwd.join(".mise.toml").is_file();
    // Read as TOML only: a pyproject without `[tool.pixi]` is not pixi.
    let has_pixi = cwd.join("pixi.toml").is_file()
        || std::fs::read_to_string(cwd.join("pyproject.toml"))
            .ok()
            .and_then(|t| t.parse::<toml::Table>().ok())
            .is_some_and(|t| t.get("tool").and_then(|t| t.get("pixi")).is_some());
    // Only a SwiftPM package that a closure provider *cannot* serve, so
    // `init` never writes a manifest `up` would then refuse
    // (`provider::swift`'s gate). The scan executes nothing, which is the
    // reason `init` uses it rather than the fuller `dump-package` check.
    let has_swift_package = cwd.join("Package.swift").is_file();
    #[cfg(feature = "research-swift-provider")]
    let swift_needs_apple =
        has_swift_package && devcroft::provider::swift_package_needs_apple_platforms(cwd);
    #[cfg(not(feature = "research-swift-provider"))]
    let swift_needs_apple = false;
    let provider = if has_flox {
        "flox"
    } else if has_devbox {
        "devbox"
    } else if has_devenv {
        "devenv"
    } else if has_flake {
        "nix"
    } else if has_mise {
        "mise"
    } else if has_pixi {
        "pixi"
    } else if swift_needs_apple {
        "swift"
    } else {
        "flox"
    };

    let manifest_toml = format!(
        "[sandbox]\nname = {name:?}\n\n[env]\nprovider = {provider:?}\n\n\
         # Uncomment to configure the network policy:\n\
         #\n\
         # [network]\n\
         # default = \"deny\"\n\
         # allow = [\"api.example.com\"]\n"
    );

    let mut notes: Vec<String> = Vec::new();
    let mut note = |s: &str| notes.push(s.to_string());

    if has_flox {
        note("devcroft: found an existing flox environment (.flox/); ready for `devcroft up`.");
        if has_devbox {
            note(
                "devcroft: a devbox project (devbox.json) was also found; `provider = \"devbox\"` \
                 is available if you'd rather use that instead.",
            );
        }
        if has_devenv {
            note(
                "devcroft: a devenv project (devenv.nix) was also found; `provider = \"devenv\"` \
                 is available if you'd rather use that instead.",
            );
        }
        if has_flake {
            note(
                "devcroft: a nix flake (flake.nix) was also found; `provider = \"nix\"` is \
                 available if you'd rather use that instead.",
            );
        }
    } else if has_devbox {
        if !cwd.join("devbox.lock").is_file() {
            note("devcroft: found an existing devbox project (devbox.json) with no devbox.lock.");
            note("devcroft: run `devbox install` before `devcroft up`.");
        } else {
            note(
                "devcroft: found an existing devbox project (devbox.json); ready for `devcroft up`.",
            );
        }
        if has_devenv {
            note(
                "devcroft: a devenv project (devenv.nix) was also found; `provider = \"devenv\"` \
                 is available if you'd rather use that instead.",
            );
        }
        if has_flake {
            note(
                "devcroft: a nix flake (flake.nix) was also found; `provider = \"nix\"` is \
                 available if you'd rather use that instead.",
            );
        }
    } else if has_devenv {
        if !cwd.join("devenv.lock").is_file() {
            note("devcroft: found an existing devenv project (devenv.nix) with no devenv.lock.");
            note("devcroft: run `devenv update` before `devcroft up`.");
        } else {
            note(
                "devcroft: found an existing devenv project (devenv.nix); ready for `devcroft up`.",
            );
        }
        if has_flake {
            note(
                "devcroft: a nix flake (flake.nix) was also found; `provider = \"nix\"` is \
                 available if you'd rather use that instead.",
            );
        }
    } else if has_flake {
        if cwd.join("flake.lock").is_file() {
            note(
                "devcroft: found an existing nix flake (flake.nix) with flake.lock; ready for \
                 `devcroft up`.",
            );
        } else {
            note("devcroft: found flake.nix but no flake.lock.");
            note("devcroft: run `nix flake lock` before `devcroft up`.");
        }
    } else if has_mise {
        note(
            "devcroft: found a mise definition; artifact tier, any backend the lock pins, installed confined. Run `mise lock` and `devcroft doctor` before `devcroft up`. Tasks require mise run outside the sandbox.",
        );
    } else if has_pixi {
        note(
            "devcroft: found a pixi workspace; artifact tier, Conda and PyPI packages from any HTTPS channel, installed confined. Run `pixi lock` and `devcroft doctor` before `devcroft up`. Tasks are not runnable by name inside the sandbox.",
        );
    } else if has_swift_package && cfg!(not(feature = "research-swift-provider")) {
        note(
            "devcroft: found a SwiftPM package (Package.swift); this devcroft has no native \
             Swift provider, because it would run the host's Xcode, shell and utilities \
             inside the sandbox.",
        );
        note(
            "devcroft: the manifest keeps `provider = \"flox\"`: run `flox init` and add a \
             Swift toolchain (`flox install swift`), or write a flake.nix with one and set \
             `provider = \"nix\"`.",
        );
    } else if has_swift_package && !swift_needs_apple {
        note(
            "devcroft: found a SwiftPM package (Package.swift) with no sign that it needs \
             Apple platforms — no Apple-only import, no Info.plist, entitlements, \
             .xcodeproj or asset catalog.",
        );
        note(
            "devcroft: a closure provider serves it better (reproducible across machines, \
             and `up` does not run Package.swift on the host), so the manifest keeps \
             `provider = \"flox\"` — run `flox init` and add the swift package.",
        );
        note(
            "devcroft: `provider = \"swift\"` is for projects that cannot be built or \
             produced without Apple platforms; devcroft refuses it for this one.",
        );
    } else if has_swift_package {
        note("devcroft: found a SwiftPM package (Package.swift); wrote `provider = \"swift\"`.");
        note(
            "devcroft: note: swift is devcroft's only artifact-tier provider — the toolchain \
             comes from this host, so the same Package.swift can behave differently on another \
             machine.",
        );
        note(
            "devcroft: note: resolving it runs Package.swift, which is a Swift program, on the \
             host at every `up`. Treat `devcroft up` on a repository you have not read as \
             running its code.",
        );
        note(
            "devcroft: for a reproducible Swift environment instead, run `flox init`, add the \
             swift package, and change provider back to \"flox\".",
        );
    } else if cwd.join("rust-toolchain.toml").exists() {
        note("devcroft: found rust-toolchain.toml but no .flox/ environment.");
        note(
            "devcroft: rustup alone can't provide a complete build environment (no C toolchain, \
             no other language runtimes) — run `flox init`, then add the pinned Rust channel \
             (via the fenix or rust-overlay flox package) before `devcroft up`.",
        );
    } else if cwd.join(".nvmrc").exists() {
        note("devcroft: found .nvmrc but no .flox/ environment.");
        note(
            "devcroft: nvm alone can't provide a complete build environment — run `flox init`, \
             then pin the Node.js version from .nvmrc before `devcroft up`.",
        );
    } else if cwd.join(".python-version").exists() {
        note("devcroft: found .python-version but no .flox/ environment.");
        note(
            "devcroft: pyenv alone can't provide a complete build environment — run `flox init`, \
             then pin the Python version from .python-version before `devcroft up`.",
        );
    } else {
        note("devcroft: no .flox/ environment found; run `flox init` before `devcroft up`.");
    }
    note(
        "devcroft: this checkout is untrusted until you run `devcroft trust` \
         (approval binds this checkout and the exact manifest SHA-256).",
    );

    Ok(InitPlan {
        manifest_path,
        manifest_toml,
        notes,
        claude_hook,
    })
}

/// `init --agent claude-code`: the denial hook (`devcroft::agent_hook`),
/// written once for the user to commit — never generated at `up`, which
/// would put devcroft's requirement in the user's tree unasked.
fn init_claude_code_hook(project_root: &std::path::Path) -> i32 {
    use devcroft::agent_hook::CLAUDE_CODE_SCRIPT_BODY;
    let plan = match plan_claude_code_hook(project_root) {
        Ok(p) => p,
        Err((msg, code)) => {
            eprintln!("{msg}");
            return code;
        }
    };
    let write = |path: &std::path::Path, text: &str| {
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(path, text))
            .map_err(|e| eprintln!("devcroft init: writing {}: {e}", path.display()))
    };
    if write(&plan.script_path, CLAUDE_CODE_SCRIPT_BODY).is_err() {
        return 1;
    }
    println!("devcroft: wrote {}", plan.script_path.display());
    match plan.settings_update {
        Some(text) => {
            if write(&plan.settings_path, &text).is_err() {
                return 1;
            }
            println!(
                "devcroft: added the hook to {} (PostToolUseFailure)",
                plan.settings_path.display()
            );
        }
        None => println!(
            "devcroft: {} already runs the hook",
            plan.settings_path.display()
        ),
    }
    println!(
        "devcroft: commit both. Inside the sandbox, a tool call the policy refuses now tells \
         Claude Code what was refused and what the sandbox grants; other failures are untouched."
    );
    0
}

/// `__bind_probe <port>`: applies a deny-default network policy that
/// grants exactly one loopback port, then tries to bind it. Exit 0 means
/// binding works under a deny-default policy on this host; anything else
/// means it does not.
///
/// A separate process because the restriction is **irreversible** —
/// applying it inside `doctor` would leave every later check running
/// under a sandbox policy, which is both wrong and undebuggable. Same
/// reasoning, and the same hidden-subcommand shape, as `__keeper`.
///
/// The probe is the real mechanism, not an approximation: it builds the
/// same `CapabilityPlan` a manifest with `network.default = "deny"` and
/// `ports = [N]` compiles to, so a host where this fails is exactly a
/// host where such a manifest's services fail to bind.
fn bind_probe_main(args: &[String]) -> i32 {
    let Some(port) = args.first().and_then(|p| p.parse::<u16>().ok()) else {
        eprintln!("devcroft __bind_probe: usage: devcroft __bind_probe <port>");
        return 2;
    };

    let plan = devcroft::policy::CapabilityPlan {
        filesystem_allow: Vec::new(),
        filesystem_read: Vec::new(),
        filesystem_read_noexec: Vec::new(),
        filesystem_deny: Vec::new(),
        filesystem_write_deny: Vec::new(),
        local_temp: None,
        filesystem_write_except: Vec::new(),
        filesystem_metadata: Vec::new(),
        filesystem_mask: Vec::new(),
        filesystem_readonly_protect: Vec::new(),
        network_block: true,
        network_ports: vec![port],
        network_loopback_any: false,
        network_proxy_port: None,
        // This probe is about TCP port binding; it creates no unix sockets.
        unix_socket_bind: Vec::new(),
        mach_lookup_deny: Vec::new(),
        mach_lookup_allow: Vec::new(),
        // The only value `to_capability_set` accepts; anything else
        // panics there rather than silently meaning something.
        signal_mode: "isolated".to_string(),
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let Ok(caps) = plan.to_capability_set(&cwd) else {
        return 1;
    };
    if nono::Sandbox::apply_auto(&caps).is_err() {
        return 1;
    }

    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(_) => 0,
        Err(_) => 1,
    }
}

/// Whether this host could give a fleet agent its own network namespace,
/// which is what lets N agents each bind the same service port
/// (`add-linux-agent-fleet`'s `service-ports`) — **and**, on the same
/// line, whether it can give every sandbox its own mount namespace
/// (`add-mount-isolation`'s `filesystem-view`).
///
/// One probe, one report, deliberately (design.md M4: "extends the same
/// report rather than adding a second probe"). Both rest on the identical
/// unprivileged user namespace — `netns::probe`'s own child adds
/// `CLONE_NEWNET` to that `unshare()` call, `fleet::mount`'s adds
/// `CLONE_NEWNS`, and the three things that can independently deny either
/// (a container runtime's seccomp profile, an AppArmor policy restricting
/// unprivileged user namespaces, `max_user_namespaces`) all gate the user
/// namespace itself, not which companion namespace type rides with it. A
/// second fork here to prove that again would cost without telling the
/// operator anything the first one didn't already.
///
/// Reported as `[INFO]`, never `[FAIL]`, for network isolation:  `up`
/// already degrades gracefully when it is unavailable (a qualifying
/// sandbox falls back to the host's shared port table with a warning
/// rather than failing), so a host that cannot do this is not broken —
/// it just does not get the port-isolation fix for sandboxes with
/// `network.default = "deny"`, no `network.allow`, and declared services
/// or ports. Mount isolation has no such fallback (design.md M4: it fails
/// closed rather than starting a sandbox weaker than its rendered
/// policy claims), so this same unavailability is what `up` reports as a
/// hard failure for every sandbox on such a host, not a degrade.
///
/// No longer fleet-only, and this doc corrected accordingly: `up` itself
/// uses network isolation today for any qualifying single sandbox
/// (`CompiledPolicy::wants_network_isolation`), which is what makes two
/// sandboxes each declaring Postgres on 5432 stop colliding, and mount
/// isolation for every sandbox unconditionally. Fleet, once built, is a
/// second consumer of both primitives.
///
/// Probed by attempting it in a throwaway child rather than reading a
/// sysctl: seccomp, AppArmor and `max_user_namespaces` can each deny it
/// independently, and no single readable value predicts all three — the
/// same reason `doctor_backend` probes Landlock for real.
fn doctor_agent_namespaces() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    match devcroft::fleet::netns::probe(&exe) {
        Ok(true) => println!(
            "[INFO] namespaces: available on this host — sandboxes with \
             `network.default = \"deny\"`, no `network.allow`, and services or \
             `network.ports` each get their own port table, and every sandbox \
             gets its own filesystem view (mount isolation)"
        ),
        // Two different fallbacks, and which one applies is a platform
        // question, not a host one: `up` refuses to start a Linux sandbox
        // weaker than its rendered policy claims, but macOS has no
        // mount-namespace primitive at all, so refusing there would remove
        // the Seatbelt boundary rather than tighten it. Saying "fails
        // outright" on macOS was simply untrue — `up` warns and proceeds —
        // and this is a user-facing surface, which this capability's own
        // "verified before claimed" requirement covers.
        Ok(false) | Err(_) if cfg!(target_os = "linux") => println!(
            "[INFO] namespaces: unavailable on this host; qualifying sandboxes \
             fall back to the host's shared port table for network isolation \
             (and `up` warns when that happens), and `up` fails outright for \
             mount isolation rather than starting a sandbox weaker than its \
             rendered policy claims"
        ),
        Ok(false) | Err(_) => println!(
            "[INFO] namespaces: not available on this platform (Linux-only); \
             sandboxes share the host's port table, and each is confined by \
             Seatbelt alone with no filesystem view. A pathname unix socket \
             the policy did not grant is still unreachable under \
             `network.default = \"deny\"` — Seatbelt mediates that on the \
             network axis instead (see the `pathname-unix-sockets` capability \
             below)"
        ),
    }
}

/// Probe: with this platform's real sandbox applied, can this process
/// still `connect()` to a pathname unix socket it was not granted?
///
/// **The mechanism under test is platform-specific, and deliberately so**
/// — the two platforms close the same gap on different axes, which is the
/// whole reason `tests/unix_socket_not_mediated.rs` asserts two different
/// failure shapes rather than one shared assertion:
///
/// - **Linux** (`add-mount-isolation` task 4.1): the mount view is the
///   mechanism. This probe constructs a real view before applying
///   Landlock, so an ungranted socket's path does not resolve at all and
///   `connect()` fails `ENOENT`. Landlock itself mediates no AF_UNIX
///   operation, which is exactly the gap the view exists to close.
/// - **macOS** (`add-macos-unix-socket-scoping`): there is no mount view
///   to build, and none is needed. Seatbelt classifies a unix-socket
///   `connect()` as `network-outbound`, so the deny-default network mode
///   devcroft already compiles is what mediates it, and an ungranted
///   socket fails `EPERM` against a path that still resolves. This probe
///   therefore applies `block_network()` — the same `NetworkMode::Blocked`
///   a `network.default = "deny"` manifest compiles to — rather than a
///   mount view.
///
/// Argument 1 is the socket path. `--grant` grants that socket through
/// whichever mechanism the platform uses: on Linux, read-write in *both*
/// the mount view and the `CapabilitySet` (built from the identical grant
/// list, same reasoning as `up`'s own `resolved_grants`/
/// `to_capability_set` split in `policy/capability_set.rs` — a probe that
/// let the two diverge would prove nothing about what a real sandbox
/// does); on macOS, a `nono::UnixSocketCapability` for that path, which is
/// the only thing that admits a socket through `(deny network*)`.
///
/// A filesystem grant is *not* the macOS analogue and is not used as one:
/// measured live, an `FsCapability` for the socket makes `stat()` succeed
/// and leaves `connect()` refused, because the two are orthogonal layers
/// in the backend library (nono #696). That measurement is why the macOS
/// branch grants a `UnixSocketCapability` and nothing else.
///
/// Exit 0 = connected, 1 = refused, 2 = setup failure.
fn uds_probe_main(args: &[String]) -> i32 {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let Some(sock) = args.first() else {
        eprintln!("devcroft __uds_probe: usage: <socket-path> [--grant]");
        return 2;
    };
    let grant = args.iter().any(|a| a == "--grant");

    // Always grant cwd, so the process can function at all — mirrors a
    // real sandbox, where the project root is granted by default.
    let Ok(cwd) = std::env::current_dir() else {
        return 2;
    };
    let mut grants = vec![devcroft::policy::ResolvedGrant {
        path: cwd,
        mode: nono::AccessMode::ReadWrite,
    }];
    if grant {
        grants.push(devcroft::policy::ResolvedGrant {
            path: std::path::PathBuf::from(sock),
            mode: nono::AccessMode::ReadWrite,
        });
    }

    // Mount isolation first, matching the real ordering (`up.rs`'s
    // `pre_exec`: view constructed, then exec, then the keeper applies
    // Landlock to itself) — a `pivot_root`ed process is what then
    // self-restricts, not the other way around.
    #[cfg(target_os = "linux")]
    {
        if let Err(e) = devcroft::fleet::mount::enter_mount_namespace() {
            eprintln!("devcroft __uds_probe: entering mount namespace: {e}");
            return 2;
        }
        if let Err(e) = devcroft::fleet::mount::make_propagation_private() {
            eprintln!("devcroft __uds_probe: making propagation private: {e}");
            return 2;
        }
        let new_root =
            std::env::temp_dir().join(format!("devcroft-uds-probe-root-{}", std::process::id()));
        if std::fs::create_dir_all(&new_root).is_err() {
            return 2;
        }
        if let Err(e) = devcroft::fleet::mount::construct_view(
            &new_root,
            &grants,
            None,
            devcroft::fleet::mount::ProcMount::HostBind,
            None,
            None,
            &Default::default(),
        ) {
            eprintln!("devcroft __uds_probe: constructing view: {e}");
            return 2;
        }
    }

    let mut caps = nono::CapabilitySet::new();
    for g in &grants {
        // A unix socket special file is not a directory — `allow_file`,
        // not `allow_path`, matching `capability_set.rs`'s own `grant()`.
        let result = if g.path.is_dir() {
            caps.allow_path(&g.path, g.mode)
        } else {
            caps.allow_file(&g.path, g.mode)
        };
        caps = match result {
            Ok(c) => c,
            Err(e) => {
                eprintln!("devcroft __uds_probe: granting {}: {e}", g.path.display());
                return 2;
            }
        };
    }

    // The macOS mechanism, per this function's own doc: the deny-default
    // network mode is what mediates AF_UNIX here, so the probe must
    // actually be in it for a refusal to mean anything. Without this the
    // probe would measure an unrestricted-network sandbox, which reaches
    // every world-accessible socket on the host — the gap itself, not the
    // fix.
    #[cfg(target_os = "macos")]
    {
        caps = caps.block_network();
        if grant {
            caps = match caps.allow_unix_socket(sock, nono::UnixSocketMode::Connect) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("devcroft __uds_probe: granting unix socket {sock}: {e}");
                    return 2;
                }
            };
        }
    }

    if let Err(e) = nono::Sandbox::apply_auto(&caps) {
        eprintln!("devcroft __uds_probe: apply_auto failed: {e}");
        return 2;
    }

    match UnixStream::connect(sock) {
        Ok(mut s) => {
            let _ = s.write_all(b"ping");
            0
        }
        Err(e) => {
            eprintln!("devcroft __uds_probe: connect refused: {e}");
            1
        }
    }
}

/// Probe: with devcroft's *default* `CapabilitySet` applied — the same
/// one `CapabilityPlan::to_capability_set` builds, `set_signal_mode`
/// called and nothing else, `IpcMode` left at whatever `nono` defaults
/// to — can this process still `connect()` to an *abstract* unix socket
/// (`@`-prefixed, no filesystem path)?
///
/// No mount view involved, deliberately: an abstract socket has no path
/// for `fleet::mount::construct_view` to remove, so this measures
/// Landlock/Seatbelt alone, exactly like `__uds_probe` did before
/// `add-mount-isolation` existed.
///
/// Argument 1 is the abstract name (no leading NUL — `SocketAddrExt`
/// adds it). Exit 0 = connected, 1 = refused, 2 = setup failure.
#[cfg(target_os = "linux")]
fn abstract_socket_probe_main(args: &[String]) -> i32 {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixStream};

    let Some(name) = args.first() else {
        eprintln!("devcroft __abstract_socket_probe: usage: <abstract-name>");
        return 2;
    };
    let Ok(addr) = SocketAddr::from_abstract_name(name.as_bytes()) else {
        eprintln!("devcroft __abstract_socket_probe: invalid abstract name {name}");
        return 2;
    };

    let Ok(cwd) = std::env::current_dir() else {
        return 2;
    };
    let caps = nono::CapabilitySet::new();
    let Ok(caps) = caps.allow_path(&cwd, nono::AccessMode::ReadWrite) else {
        return 2;
    };
    // The one knob devcroft's real compiled policy sets
    // (`capability_set.rs`'s `to_capability_set`) — everything else,
    // `IpcMode` included, stays at whatever this pinned `nono` defaults
    // to, exactly as a real sandbox gets it.
    let caps = caps.set_signal_mode(nono::SignalMode::Isolated);
    if let Err(e) = nono::Sandbox::apply_auto(&caps) {
        eprintln!("devcroft __abstract_socket_probe: apply_auto failed: {e}");
        return 2;
    }

    match UnixStream::connect_addr(&addr) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("devcroft __abstract_socket_probe: connect refused: {e}");
            1
        }
    }
}

/// The non-Linux counterpart to [`abstract_socket_probe_main`]. The
/// abstract namespace is a Linux concept — `nono`'s own
/// `UnixSocketCapability` doc records that abstract sockets "have no
/// analog on macOS" — so there is no property to measure here.
///
/// Exits 2 (setup failure), never 0 or 1: a probe that cannot run must
/// not report either "reachable" or "refused", both of which would be
/// read as a measurement of a socket kind this platform does not have.
#[cfg(not(target_os = "linux"))]
fn abstract_socket_probe_main(_args: &[String]) -> i32 {
    eprintln!(
        "devcroft __abstract_socket_probe: abstract unix sockets are Linux-only; \
         this platform has no equivalent to measure"
    );
    2
}

/// Two probes, deliberately separated — see the `--reachable` note.
///
/// Default (no argument): can this host create a per-agent network
/// namespace *at all*? Nothing more. This is the **capability** gate: a
/// container runtime's seccomp profile, an AppArmor policy restricting
/// unprivileged user namespaces, or an exhausted `max_user_namespaces`
/// can each deny it, and none is a devcroft bug.
///
/// `--reachable`: the full thing — namespace, loopback up, bind, and a
/// real connection. This is the **behaviour** under test.
///
/// **They must stay separate, and that was learned the hard way here.**
/// The first version of this probe did both at once, and
/// `tests/fleet_netns.rs` used it for its skip guard *and* its
/// assertion. Disabling `bring_loopback_up` to check the tests had
/// teeth, they all reported `ok` — the guard had seen the same failure
/// and skipped every test silently. A regression in the feature was
/// indistinguishable from a host that cannot run it, which is the
/// failure mode this project keeps finding elsewhere (a check that
/// cannot fail on the machine you develop on) reproduced in a brand-new
/// test. The gate must therefore depend on strictly less than what the
/// test asserts.
///
/// The reachable probe binds port 0, not a fixed number: it is
/// demonstrating namespace setup, and a specific port could collide with
/// something on the *host* and read as a namespace failure. Concurrent
/// agents deliberately binding the *same* number is asserted separately,
/// where collision is the subject rather than noise.
fn netns_probe_main(args: &[String]) -> i32 {
    use std::io::{Read, Write};

    if devcroft::fleet::netns::enter_network_namespace().is_err() {
        return 1;
    }
    // Capability gate: creating the namespace is the whole question.
    if !args.iter().any(|a| a == "--reachable") {
        return 0;
    }
    if devcroft::fleet::netns::bring_loopback_up().is_err() {
        return 1;
    }

    let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
        return 1;
    };
    let Ok(addr) = listener.local_addr() else {
        return 1;
    };
    std::thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let _ = conn.write_all(b"PONG");
        }
    });

    let Ok(mut client) = std::net::TcpStream::connect(addr) else {
        return 1;
    };
    let mut buf = [0u8; 4];
    match client.read_exact(&mut buf) {
        Ok(()) if &buf == b"PONG" => 0,
        _ => 1,
    }
}

/// Simulates one fleet agent: enter a namespace, bring loopback up, bind
/// the given port, and prove this agent reaches *its own* listener.
///
/// Prints `served-by-<agent>` so the caller can verify identity rather
/// than mere success — five agents that each bound something prove
/// nothing if they all reached the same listener, which is exactly what
/// a broken namespace setup would look like.
///
/// With `--hold`, prints `READY` and then blocks, so a caller can test
/// what is reachable *from outside* while the listener is genuinely
/// live. Readiness is signalled rather than slept on: a fixed sleep
/// would make the caller's assertion depend on machine speed.
fn netns_agent_sim_main(args: &[String]) -> i32 {
    use std::io::{Read, Write};

    let Some(agent) = args.first() else {
        eprintln!("devcroft __netns_agent_sim: usage: <agent> <port> [--hold]");
        return 2;
    };
    let Some(port) = args.get(1).and_then(|p| p.parse::<u16>().ok()) else {
        eprintln!("devcroft __netns_agent_sim: usage: <agent> <port> [--hold]");
        return 2;
    };
    let hold = args.iter().any(|a| a == "--hold");

    if let Err(e) = devcroft::fleet::netns::enter_network_namespace() {
        eprintln!("entering namespace: {e}");
        return 1;
    }
    if let Err(e) = devcroft::fleet::netns::bring_loopback_up() {
        eprintln!("bringing loopback up: {e}");
        return 1;
    }

    let listener = match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("binding 127.0.0.1:{port}: {e}");
            return 1;
        }
    };

    let reply = format!("served-by-{agent}");
    let served = reply.clone();
    std::thread::spawn(move || {
        while let Ok((mut conn, _)) = listener.accept() {
            let _ = conn.write_all(served.as_bytes());
        }
    });

    if hold {
        print!("READY");
        let _ = std::io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_secs(30));
        return 0;
    }

    let mut client = match std::net::TcpStream::connect(("127.0.0.1", port)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("connecting to own listener: {e}");
            return 1;
        }
    };
    let mut buf = String::new();
    if let Err(e) = client.read_to_string(&mut buf) {
        eprintln!("reading from own listener: {e}");
        return 1;
    }
    print!("{buf}");
    if buf == reply { 0 } else { 1 }
}

/// Capability gate: can this host enter a private mount namespace at all?
/// Nothing more — mirrors `netns_probe_main`'s own split between "can this
/// happen" and "does it behave", and for the identical reason
/// (`tests/fleet_netns.rs`'s doc comment on `namespaces_available`): a gate
/// must depend on strictly less than what the tests it guards assert, or a
/// regression in the feature reads as an unsupported host.
fn mount_probe_main(_args: &[String]) -> i32 {
    if devcroft::fleet::mount::enter_mount_namespace().is_err() {
        return 1;
    }
    if devcroft::fleet::mount::make_propagation_private().is_err() {
        return 1;
    }
    0
}

/// Proves a mount made after [`devcroft::fleet::mount::make_propagation_private`]
/// does not leak to the host's own mount namespace — the property the
/// primitive exists for, not merely that the two calls returned `Ok`.
///
/// Mounts a `tmpfs` over the given (pre-existing, host-visible) directory
/// and writes a marker file into it, then signals `READY` and blocks.
/// The caller checks that same path from the host's own mount namespace:
/// if propagation were not private, the marker would be visible there too.
#[cfg(target_os = "linux")]
fn mount_isolation_sim_main(args: &[String]) -> i32 {
    use std::io::Write;

    let Some(dir) = args.first() else {
        eprintln!("devcroft __mount_isolation_sim: usage: <dir>");
        return 2;
    };

    if let Err(e) = devcroft::fleet::mount::enter_mount_namespace() {
        eprintln!("entering mount namespace: {e}");
        return 1;
    }
    if let Err(e) = devcroft::fleet::mount::make_propagation_private() {
        eprintln!("making propagation private: {e}");
        return 1;
    }

    let dir_c = match std::ffi::CString::new(dir.as_str()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("invalid path {dir}: {e}");
            return 2;
        }
    };
    let tmpfs = c"tmpfs";
    // SAFETY: `dir_c` and `tmpfs` are valid, NUL-terminated C strings; the
    // remaining arguments are null/zero as an ordinary `tmpfs` mount needs
    // no source device or extra data. `CAP_SYS_ADMIN` for this call comes
    // from the user namespace `enter_mount_namespace` already entered.
    let ret = unsafe {
        libc::mount(
            tmpfs.as_ptr(),
            dir_c.as_ptr(),
            tmpfs.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        eprintln!(
            "mounting tmpfs on {dir}: {}",
            std::io::Error::last_os_error()
        );
        return 1;
    }

    if let Err(e) = std::fs::write(std::path::Path::new(dir).join("marker"), b"present") {
        eprintln!("writing marker: {e}");
        return 1;
    }

    print!("READY");
    let _ = std::io::stdout().flush();
    std::thread::sleep(std::time::Duration::from_secs(30));
    0
}

/// The non-Linux counterpart to [`mount_isolation_sim_main`]. Mount
/// namespaces are Linux-only, so there is no propagation property to
/// demonstrate here.
///
/// Exits 2 rather than 1: `tests/fleet_mount.rs` reads a non-zero exit as
/// "the namespace could not be created", which is a host-capability
/// result; this is a platform that has no such namespace at all, and the
/// two must not be reported as the same thing.
#[cfg(not(target_os = "linux"))]
fn mount_isolation_sim_main(_args: &[String]) -> i32 {
    eprintln!(
        "devcroft __mount_isolation_sim: mount namespaces are Linux-only; \
         this platform has no equivalent"
    );
    2
}

/// Live verification for `fleet::mount::construct_view`, not a unit test.
///
/// Usage: `<project-root> <new-root-scratch-dir> [--provider-grant PATH]...
/// -- <cmd> [args...]`. Reads `<project-root>/devcroft.toml`, compiles it,
/// folds in each `--provider-grant` as though a provider resolved it
/// (`up` would call `CompiledPolicy::with_provider_grants` with the
/// provider's real resolution; this probe takes it as an argument since
/// it does not run a provider itself), resolves the grants, enters a
/// mount namespace, builds the view, and execs the given command inside
/// it. Exit code is the command's own — this is how task 4.4 ("a real
/// compile succeeds inside the view") gets checked before anything here
/// is trusted.
fn mount_view_probe_main(args: &[String]) -> i32 {
    let Some(project_root) = args.first() else {
        eprintln!(
            "devcroft __mount_view_probe: usage: <project-root> <new-root> \
             [--provider-grant PATH]... -- <cmd> [args...]"
        );
        return 2;
    };
    let Some(new_root) = args.get(1) else {
        eprintln!("devcroft __mount_view_probe: missing <new-root>");
        return 2;
    };

    let mut provider_grants = Vec::new();
    let mut proxy_socket = None;
    let mut i = 2;
    while let Some(a) = args.get(i) {
        if a == "--provider-grant" {
            let Some(v) = args.get(i + 1) else {
                eprintln!("devcroft __mount_view_probe: --provider-grant needs a value");
                return 2;
            };
            provider_grants.push(v.clone());
            i += 2;
        } else if a == "--proxy-socket" {
            let Some(v) = args.get(i + 1) else {
                eprintln!("devcroft __mount_view_probe: --proxy-socket needs a value");
                return 2;
            };
            proxy_socket = Some(std::path::PathBuf::from(v));
            i += 2;
        } else if a == "--" {
            i += 1;
            break;
        } else {
            eprintln!("devcroft __mount_view_probe: unexpected argument {a}");
            return 2;
        }
    }
    let command = &args[i..];
    let Some((cmd, cmd_args)) = command.split_first() else {
        eprintln!("devcroft __mount_view_probe: missing command after --");
        return 2;
    };

    // Must be absolute before `pivot_root`: this process's cwd stops
    // meaning what it used to the moment `construct_view` returns, so a
    // relative argument resolved *after* that point would resolve
    // against the new root instead of wherever the caller actually meant.
    let project_root = match std::fs::canonicalize(project_root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("canonicalizing {project_root}: {e}");
            return 2;
        }
    };
    let project_root = project_root.as_path();
    let config_text = match std::fs::read_to_string(project_root.join("devcroft.toml")) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("reading devcroft.toml: {e}");
            return 2;
        }
    };
    let (manifest, _warnings) = match devcroft::config::parse(&config_text) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("parsing devcroft.toml: {e}");
            return 2;
        }
    };
    let mut compiled = devcroft::policy::compile(&manifest);
    if !provider_grants.is_empty() {
        compiled = compiled.with_provider_grants(
            Box::leak(manifest.env.provider.clone().into_boxed_str()),
            &provider_grants,
        );
    }
    let plan = compiled.to_capability_plan();
    let grants = match plan.resolved_grants(project_root) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("resolving grants: {e}");
            return 2;
        }
    };

    if let Err(e) = devcroft::fleet::mount::enter_mount_namespace() {
        eprintln!("entering mount namespace: {e}");
        return 1;
    }
    if let Err(e) = devcroft::fleet::mount::make_propagation_private() {
        eprintln!("making propagation private: {e}");
        return 1;
    }
    if let Err(e) = std::fs::create_dir_all(new_root) {
        eprintln!("creating {new_root}: {e}");
        return 1;
    }
    if let Err(e) = devcroft::fleet::mount::construct_view(
        std::path::Path::new(new_root),
        &grants,
        proxy_socket.as_deref(),
        devcroft::fleet::mount::ProcMount::HostBind,
        None,
        None,
        &Default::default(),
    ) {
        eprintln!("constructing view: {e}");
        return 1;
    }

    let status = std::process::Command::new(cmd)
        .args(cmd_args)
        .current_dir(project_root)
        .status();
    match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("running {cmd}: {e}");
            1
        }
    }
}

/// Whether a sandbox on this host can bind a loopback listener under a
/// deny-default network policy (`cli` delta spec: "doctor reports whether
/// listening sockets work").
///
/// Returns `None` when the probe could not be run at all — distinct from
/// a probe that ran and said no, because reporting "listening sockets do
/// not work" on the basis of a failed fork would be a false diagnosis in
/// the one command whose job is to predict why `up` will fail.
fn probe_listening_socket() -> Option<bool> {
    // Port 0 is not usable here: the probe has to grant a *specific*
    // port in the policy and then bind that same one, which is what a
    // real `network.ports` entry does. A high, unusual port keeps the
    // chance of colliding with something already listening low; a
    // collision would report a false negative, which is why the caller
    // treats a single failure as inconclusive rather than as proof.
    const PROBE_PORT: u16 = 47823;
    let exe = std::env::current_exe().ok()?;
    let status = std::process::Command::new(exe)
        .arg("__bind_probe")
        .arg(PROBE_PORT.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    Some(status.success())
}

/// design.md decision 1's stated cost, surfaced rather than left in a
/// design doc: flox *declares* services, devcroft *supervises* them, so
/// `flox services status` run by hand reports nothing for a sandbox whose
/// services are running fine. Without this line the user's next move is
/// to conclude their services never started.
///
/// Scoped to projects that actually declare services — a project with
/// none does not need to be told who would have supervised them.
fn doctor_service_supervisor() {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Ok(manifest_path) = devcroft::config::discover(&cwd) else {
        return;
    };
    let project_root = manifest_path.parent().unwrap_or(&cwd);
    let declared = devcroft::provider::services_declared_by_flox(project_root);
    if declared.is_empty() {
        return;
    }
    println!(
        "[INFO] services: {} declared ({}) — devcroft supervises these itself, so \
         `flox services status` will not list them; use `devcroft status`/`ps`/`logs`",
        declared.len(),
        declared.join(", ")
    );
}

/// Brew prefixes whose sandbox is gone (`add-brew-package-layer` 3.6): a
/// prefix outlives its sandbox when the state was deleted by hand. Only in a
/// build with `research-brew`, on macOS.
fn doctor_brew_prefixes() {
    if !(cfg!(feature = "research-brew") && cfg!(target_os = "macos")) {
        return;
    }
    let root = std::path::Path::new(devcroft::brew_prefix::ROOT);
    let exists = |project: &std::path::Path, name: &str| {
        devcroft::lifecycle::StatePaths::new(name)
            .ok()
            .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten())
            .is_some_and(|meta| std::path::Path::new(&meta.project_root) == project)
    };
    for (prefix, project, name) in devcroft::brew_prefix::orphans(root, exists) {
        let owner = if name.is_empty() {
            "no owner file".to_owned()
        } else {
            format!("sandbox '{name}' of {project}, which no longer exists")
        };
        println!(
            "[WARN] brew prefix {}: {owner}; delete it if nothing uses it",
            prefix.display()
        );
    }
}

fn doctor_listening_sockets() {
    match probe_listening_socket() {
        Some(true) => println!(
            "[PASS] listening sockets: a deny-default network policy still permits loopback \
             binding on this host, so provider-declared services that listen on a port work"
        ),
        Some(false) => {
            println!(
                "[WARN] listening sockets: this host denies bind/listen under \
                 `network.default = \"deny\"`, so a provider-declared service that listens on \
                 a port will fail to bind"
            );
            println!(
                "       workaround: `network.default = \"allow\"`, which restores binding but \
                 drops egress filtering entirely — every outbound destination becomes reachable"
            );
        }
        None => println!(
            "[INFO] listening sockets: the probe could not be run on this host; service \
             port binding is unverified"
        ),
    }
}

/// `devcroft doctor` (cli spec's "doctor" requirement, task 7.1): reports
/// backend presence/version, kernel sandboxing capability, the provider
/// binary, ssh-config managed-section state, and — if a manifest is
/// discoverable from cwd — which of its aspects would be degraded on this
/// host. Every failure names its fix (the spec's "output SHALL be
/// actionable"). `[WARN]` findings (missing ssh-config block, a degraded
/// capability) don't fail the command — sandboxes still work without
/// them; `[FAIL]` findings (missing/incompatible backend or provider)
/// do, since nothing works without those.
fn cli_doctor() -> i32 {
    // A manifest that is there but does not parse is a configuration
    // error, not "no devcroft.toml found": reporting every provider for it
    // would probe tools the project cannot use (a standard build must not
    // run `swift` or `xcrun` for `provider = "swift"`).
    if let Some(path) = std::env::current_dir()
        .ok()
        .and_then(|cwd| devcroft::config::discover(&cwd).ok())
    {
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| devcroft::config::parse(&text).map_err(|e| e.to_string()));
        if let Err(e) = parsed {
            eprintln!("devcroft doctor: config: {}: {e}", path.display());
            return 2;
        }
    }
    println!("devcroft doctor");
    println!();

    let mut ok = true;
    ok &= doctor_backend();
    ok &= doctor_provider();
    ok &= doctor_nix_store();
    ok &= doctor_tools();
    doctor_listening_sockets();
    doctor_agent_namespaces();
    doctor_ssh_config();
    doctor_manifest_degradation();
    doctor_service_supervisor();
    doctor_brew_prefixes();
    println!();
    doctor_backend_capabilities();
    println!();
    doctor_agent_qualifications();
    doctor_agent_credential();
    doctor_vm_runtime();

    println!();
    if ok {
        println!("devcroft: all checks passed.");
        0
    } else {
        println!("devcroft: one or more checks failed; see the FAIL lines above for the fix.");
        1
    }
}

/// `use-nono-library` task group 5: the process tier's backend is a
/// linked crate now, not a binary on `PATH` — there is no version to
/// probe and no schema to validate (lifecycle spec: "The process tier
/// requires no external backend binary"). What's left is a genuine
/// platform-support question, which the library answers directly:
/// `Sandbox::support_info()` reports Landlock ABI level on Linux or
/// Seatbelt availability on macOS, so this just surfaces its verdict
/// (policy spec: "Degraded capabilities are reported from the enforcement
/// layer... by asking the enforcement layer what the running platform
/// supports").
fn doctor_backend() -> bool {
    // Via the lib rather than `nono::` directly, so the integration
    // tests' own process-tier gate can ask the identical question — see
    // `policy::backend_support`.
    let support = devcroft::policy::backend_support();
    if support.is_supported {
        println!("[PASS] backend: {} — {}", support.platform, support.details);
    } else {
        println!(
            "[FAIL] backend: {} does not support sandboxing — {}",
            support.platform, support.details
        );
    }
    support.is_supported
}

/// `add-backend-capabilities` task 2.1/2.2: the declared capability
/// matrix (`backend_capabilities::capabilities()`) against what this
/// host can actually provide.
///
/// **Never fails `doctor`** — a `[FAIL]` here would mean "this host
/// cannot do something devcroft claims to enforce", which is real for
/// `NotAdopted`/`Unsupported`/`NotApplicable`/`Unverified` entries by
/// definition, not a broken host. Reported as `[INFO]` throughout, matching
/// `doctor_agent_namespaces`'s own reasoning for the identical choice.
///
/// Spec: "`doctor` SHALL NOT probe the host" for `NotAdopted` entries —
/// enforced here by construction, not by a per-entry check: only
/// `Enforced`/`EnforcedWithNamedDegradation` entries ever reach
/// `probe_here()`, and `NotAdopted` entries never carry a probe function
/// at all (asserted in `backend_capabilities`'s own
/// `not_adopted_entries_carry_no_host_probe` test).
fn doctor_backend_capabilities() {
    use devcroft::backend_capabilities::{Status, capabilities};

    println!("capabilities (add-backend-capabilities):");
    for cap in capabilities() {
        let declared = cap.status_here();
        match declared.status {
            Status::NotAdopted => {
                println!("  [INFO] {:<32} not-adopted", cap.name);
            }
            Status::Unsupported => {
                println!("  [INFO] {:<32} unsupported on this platform", cap.name);
            }
            Status::NotApplicable => {
                println!("  [INFO] {:<32} not-applicable on this platform", cap.name);
            }
            Status::Unverified => {
                println!(
                    "  [INFO] {:<32} unverified — declared status is a belief, not a measurement",
                    cap.name
                );
            }
            Status::Enforced | Status::EnforcedWithNamedDegradation => {
                let label = if declared.status == Status::Enforced {
                    "enforced"
                } else {
                    "enforced (degraded)"
                };
                match cap.probe_here() {
                    Some(probe) if probe() => {
                        println!(
                            "  [INFO] {:<32} {label}, and available on this host",
                            cap.name
                        );
                    }
                    Some(_) => {
                        println!(
                            "  [INFO] {:<32} {label} by devcroft, but UNAVAILABLE on this host \
                             — see `doctor`'s namespace/backend lines above for why",
                            cap.name
                        );
                    }
                    None => {
                        println!("  [INFO] {:<32} {label}", cap.name);
                    }
                }
            }
        }
    }
}

/// Reports recipe qualification rows for the current platform from the
/// single embedded qualification record (`add-agent-packages` 0.5).
fn doctor_agent_qualifications() {
    use devcroft::agent_qualification::{QualificationRecord, RowVerdict};

    let platform = QualificationRecord::current_platform();
    let record = match QualificationRecord::embedded() {
        Ok(r) => r,
        Err(e) => {
            println!("  [FAIL] agent qualification: {e}");
            return;
        }
    };

    let rows: Vec<_> = record
        .rows
        .iter()
        .filter(|r| r.platform == platform)
        .collect();
    if rows.is_empty() {
        println!("  [INFO] agent qualification: no qualified recipes recorded for {platform} yet");
        return;
    }

    for row in rows {
        match row.evaluate() {
            RowVerdict::Qualified => {
                println!(
                    "  [OK]   agent qualification: {} {} ({}, {})",
                    row.recipe, row.recipe_version, row.launch_path, row.auth_mode
                );
            }
            RowVerdict::Unqualified { reasons } => {
                let joined: Vec<String> = reasons.iter().map(ToString::to_string).collect();
                println!(
                    "  [WARN] agent qualification: {} {} ({}, {}) unqualified ({})",
                    row.recipe,
                    row.recipe_version,
                    row.launch_path,
                    row.auth_mode,
                    joined.join("; ")
                );
            }
        }
    }
}

/// Read-only prerequisite report for `[agent]` / `[agent.credentials.<recipe>]`
/// (never executes the credential command or downloads any object).
fn doctor_agent_credential() {
    let Ok(user_config) = devcroft::config::load_user_config() else {
        return;
    };
    let Some(sel) = user_config.agent.as_ref() else {
        return;
    };
    let Ok(catalog) = devcroft::agent_package::Catalog::load() else {
        return;
    };
    let Ok(loaded) = catalog.find(&sel.name, sel.version.as_deref()) else {
        println!(
            "  [WARN] agent recipe `{}`: not found in embedded or user recipes",
            sel.name
        );
        return;
    };
    let platform = devcroft::agent_qualification::QualificationRecord::current_platform();
    let mode = sel.auth.as_deref().unwrap_or(&loaded.default_auth);
    let Ok(resolved) = loaded.resolve(platform, Some(mode)) else {
        println!(
            "  [WARN] agent recipe `{}` ({}) unsupported for platform `{platform}` / auth `{mode}`",
            sel.name, loaded.version
        );
        return;
    };
    if let Some(broker) = &resolved.auth.broker {
        let host_val = std::env::var(&broker.env).ok();
        let st = devcroft::agent_package::inspect_credential_status(
            &broker.env,
            &user_config,
            &resolved.name,
            host_val.as_deref(),
        );
        println!(
            "  [INFO] agent credential ({} / {}): {}",
            resolved.name, broker.env, st
        );
    }
}

fn doctor_vm_runtime() {
    let host = devcroft::vm::current_host_platform();
    let qual = devcroft::vm::qualification_for(host);
    println!("opt-in vm runtime:");
    match qual.status {
        devcroft::vm::QualificationStatus::QualifiedOptIn {
            adapter,
            guest_target,
            min_os,
            ..
        } => {
            println!(
                "  [INFO] vm-runtime:                      qualified-opt-in ({} -> {}, {min_os}; default remains process)",
                adapter.as_str(),
                guest_target.as_str()
            );
        }
        devcroft::vm::QualificationStatus::Unqualified { reason, .. } => {
            println!(
                "  [INFO] vm-runtime:                      unqualified on {} ({reason})",
                host.as_str()
            );
        }
    }
    match devcroft::vm::inspect_default_vm_bundle() {
        Ok(Some(bundle)) => println!(
            "  [INFO] vm-artifacts:                    installed ({}{}, {} -> {})",
            bundle.manifest_version,
            if bundle.has_workload {
                " +workload"
            } else {
                ""
            },
            bundle.target.as_str(),
            bundle.manifest_path.display()
        ),
        Ok(None) => println!(
            "  [INFO] vm-artifacts:                    not installed (run `devcroft runtime install-local ...` or pass `--vm-manifest`)"
        ),
        Err(e) => println!("  [INFO] vm-artifacts:                    error reading bundle ({e})"),
    }
}

/// Checks the provider **this project actually declares**, not every
/// provider devcroft can drive.
///
/// This used to fail `doctor` whenever `flox` was absent, unconditionally
/// — so a project with `provider = "nix"`, on a host that deliberately
/// has no flox, was told its environment was broken. Worse, the check
/// short-circuited: a missing flox meant the nix probe never ran, so the
/// one provider that project depends on went entirely unreported. The
/// nix check had the rule right all along ("only needed for projects
/// with `provider = \"nix\"`"); it just wasn't applied symmetrically.
///
/// With a manifest, the declared provider is required and the others are
/// irrelevant. Without one, nothing is required — devcroft cannot know
/// what a future manifest will ask for, so both are reported as
/// information rather than as a verdict.
fn doctor_mise_provider() -> bool {
    let root = std::env::current_dir()
        .ok()
        .and_then(|cwd| devcroft::config::discover(&cwd).ok())
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    let Some(root) = root else {
        println!("[FAIL] provider: cannot locate this mise project's devcroft.toml");
        return false;
    };
    match devcroft::provider::diagnose_mise(&root) {
        Ok(message) => {
            println!("[PASS] provider: mise {message}");
            true
        }
        Err(error) => {
            println!("[FAIL] provider: {error}");
            false
        }
    }
}

fn doctor_pixi_provider() -> bool {
    let root = std::env::current_dir()
        .ok()
        .and_then(|cwd| devcroft::config::discover(&cwd).ok())
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    let Some(root) = root else {
        println!("[FAIL] provider: cannot locate this pixi project's devcroft.toml");
        return false;
    };
    match devcroft::provider::diagnose_pixi(&root) {
        Ok(message) => {
            println!("[PASS] provider: pixi {message}");
            true
        }
        Err(error) => {
            println!("[FAIL] provider: {error}");
            false
        }
    }
}

fn doctor_provider() -> bool {
    match discovered_provider() {
        Some(provider) => match provider.as_str() {
            "nix" => doctor_nix_provider(true),
            "devbox" => doctor_devbox_provider(true),
            "devenv" => doctor_devenv_provider(true),
            #[cfg(feature = "research-swift-provider")]
            "swift" => doctor_swift_provider(true),
            "mise" => doctor_mise_provider(),
            "pixi" => doctor_pixi_provider(),
            // `config::parse` normalizes and rejects anything else, so
            // this is flox or a provider that could not exist.
            _ => doctor_flox_provider(true),
        },
        None => {
            println!(
                "[INFO] provider: no devcroft.toml found from here; \
                 reporting every provider, requiring none"
            );
            let flox = doctor_flox_provider(false);
            let nix = doctor_nix_provider(false);
            let devbox = doctor_devbox_provider(false);
            let devenv = doctor_devenv_provider(false);
            let _ = (flox, nix, devbox, devenv);
            true
        }
    }
}

/// The user's tooling layer (`add-agent-workload` task 5.1): none configured
/// is not a problem and says so; one configured is resolved, as `up` would,
/// so a layer that cannot be used fails here, with its fix, rather than at
/// the next `up`. Resolving rather than probing the provider's binary,
/// because a binary on `PATH` says nothing about a lock or a store
/// (CLAUDE.md: guard on the capability, never on the binary).
fn doctor_tools() -> bool {
    let config = match devcroft::config::load_user_config() {
        Ok(config) => config,
        Err(e) => {
            println!("[FAIL] tools: {e}");
            return false;
        }
    };
    let layer = match devcroft::tooling::select(None, &config) {
        Ok(Some(layer)) => layer,
        Ok(None) => {
            println!(
                "[INFO] tools: no tooling layer configured ({}); `up --tools <dir>` names one \
                 for a single run",
                devcroft::config::user_config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| format!("~/.config/{}", devcroft::config::USER_CONFIG_FILE))
            );
            return true;
        }
        Err(e) => {
            println!("[FAIL] tools: {e}");
            return false;
        }
    };
    match devcroft::tooling::resolve(&layer) {
        Ok(resolved) => {
            println!(
                "[PASS] tools: {} ({}) resolves, {} PATH entr{} after the project's",
                layer.path.display(),
                layer.provider.static_name(),
                resolved.path_entries.len(),
                if resolved.path_entries.len() == 1 {
                    "y"
                } else {
                    "ies"
                }
            );
            true
        }
        Err(e) => {
            println!("[FAIL] tools: {e}");
            false
        }
    }
}

/// The `env.provider` of the manifest discovered from the cwd, if any.
fn discovered_provider() -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let path = devcroft::config::discover(&cwd).ok()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let (manifest, _warnings) = devcroft::config::parse(&text).ok()?;
    Some(manifest.env.provider)
}

/// `required` distinguishes "this project depends on it" (absence is a
/// `FAIL`) from "reporting what's available" (absence is a `WARN` and
/// does not fail `doctor`).
fn doctor_flox_provider(required: bool) -> bool {
    match std::process::Command::new("flox").arg("--version").output() {
        Ok(out) if out.status.success() => {
            println!(
                "[PASS] provider: flox found ({})",
                String::from_utf8_lossy(&out.stdout).trim()
            );
            true
        }
        _ if required => {
            println!("[FAIL] provider: flox not found on PATH — install it from https://flox.dev");
            false
        }
        _ => {
            println!(
                "[WARN] provider: flox not found on PATH — only needed for projects with \
                 `provider = \"flox\"`"
            );
            true
        }
    }
}

/// nix is an alternative to flox, not a hard requirement of every host
/// devcroft runs on the way flox currently is — a host that only ever
/// runs flox-backed sandboxes with no interest in nix shouldn't have
/// `doctor` fail over it. So absence is `[WARN]`, not `[FAIL]`. But once
/// `nix` *is* present, a project can declare `provider = "nix"` and
/// depend on it working, so a broken installation (flakes not enabled,
/// design.md decision 5) is a real `[FAIL]`, same severity flox's own
/// absence gets.
fn doctor_nix_provider(required: bool) -> bool {
    let found = std::process::Command::new("nix")
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success());
    let Some(out) = found else {
        if required {
            println!(
                "[FAIL] provider: nix not found on PATH, but this project declares \
                 `provider = \"nix\"` — install it from https://nixos.org/download"
            );
            return false;
        }
        println!(
            "[WARN] provider: nix not found on PATH — only needed for projects with `provider = \"nix\"`"
        );
        return true;
    };
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();

    // A real evaluation, not `nix flake --help`. Printing help does not
    // touch the experimental feature at all, so the old probe returned
    // success on a host where flakes were genuinely disabled — a false
    // `[PASS]` in the one command whose entire job is to predict why
    // `up` will fail. Caught by hitting exactly that: `doctor` reporting
    // "flakes enabled" while provider resolution failed on the very next
    // line with "experimental Nix feature 'nix-command' is disabled".
    //
    // `nix eval --expr` requires `nix-command`, which is what provider
    // resolution actually failed on. It does not separately prove the
    // `flakes` feature is on — but it is strictly better than a probe
    // that proves nothing, and it is the same "probe the capability,
    // never infer it from the binary being present" rule the
    // gvisor-backend check already follows.
    let flakes_enabled = std::process::Command::new("nix")
        .arg("eval")
        .arg("--expr")
        .arg("1")
        .output()
        .is_ok_and(|o| o.status.success());
    if flakes_enabled {
        println!("[PASS] provider: nix found ({version}), flakes enabled");
        true
    } else {
        println!(
            "[FAIL] provider: nix found ({version}) but flake commands are rejected — add \
             `experimental-features = nix-command flakes` to nix.conf"
        );
        false
    }
}

/// The substrate all three providers share, checked once rather than
/// three times.
///
/// flox, nix and devbox build through the same store, so a daemon that is
/// not listening breaks every one of them at `up` — while each provider's
/// own probe still passes, because `flox --version`, `nix eval --expr 1`
/// and `devbox version` are all satisfied without a store. That is the
/// same "probe the capability, never infer it from the binary being
/// present" rule the nix check above already records, applied one level
/// down; it was added after `doctor` printed "all checks passed" on a host
/// where provider resolution failed on the very next command, which is the
/// precise outcome the rule exists to prevent.
fn doctor_nix_store() -> bool {
    let socket = std::path::Path::new(devcroft::provider::NIX_DAEMON_SOCKET);
    if !socket.exists() {
        // No daemon is not the same as no store: a single-user install has
        // none and builds fine, and a host with no Nix at all is already
        // reported by the provider lines above. Silence is right here —
        // `doctor` should not invent a finding out of an absence that means
        // nothing.
        return true;
    }
    if devcroft::provider::host_can_build_nix_closures() {
        println!("[PASS] nix store: the daemon socket accepts connections");
        true
    } else {
        println!(
            "[FAIL] nix store: {} exists but refuses connections — the nix daemon is not \
             running, and every provider materializes through it, so `up` will fail for \
             flox, nix and devbox alike; start it with your installer's service command \
             (e.g. `systemctl start nix-daemon`)",
            socket.display()
        );
        false
    }
}

/// Two probes, not one (design.md decision 4): devbox is a frontend over
/// Nix and cannot resolve anything without it, so a missing Nix must be
/// reported as *devbox's* unmet requirement — never as "switch
/// providers" — matching `provider::devbox`'s own `up`-time precondition,
/// which names `nix` itself for exactly the same reason.
fn doctor_devbox_provider(required: bool) -> bool {
    let devbox_found = std::process::Command::new("devbox")
        .arg("version")
        .output()
        .ok()
        .filter(|out| out.status.success());
    let Some(out) = devbox_found else {
        if required {
            println!(
                "[FAIL] provider: devbox not found on PATH, but this project declares \
                 `provider = \"devbox\"` — install it from https://www.jetify.com/devbox"
            );
            return false;
        }
        println!(
            "[WARN] provider: devbox not found on PATH — only needed for projects with \
             `provider = \"devbox\"`"
        );
        return true;
    };
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();

    // `nix eval --expr 1`, not `nix --version` — the same probe the nix
    // provider's own check settled on, and for the same reason this
    // command already learned once: printing a version (or a help page)
    // proves the binary exists and nothing about whether it can
    // evaluate, which is what devbox actually needs. A version check
    // here would reproduce exactly the false `[PASS]` the nix check was
    // fixed for.
    let nix_usable = std::process::Command::new("nix")
        .arg("eval")
        .arg("--expr")
        .arg("1")
        .output()
        .is_ok_and(|o| o.status.success());
    if nix_usable {
        println!("[PASS] provider: devbox found ({version}), nix usable");
        true
    } else if required {
        println!(
            "[FAIL] provider: devbox found ({version}) but Nix is not usable — devbox is a \
             frontend over Nix and cannot resolve packages without it; install it from \
             https://nixos.org/download"
        );
        false
    } else {
        println!(
            "[WARN] provider: devbox found ({version}) but Nix is not usable — needed only if \
             a project declares `provider = \"devbox\"`"
        );
        true
    }
}

/// The swift arm: every precondition the provider resolves against, probed
/// the way resolution probes it, with the fix named on each failure.
///
/// Four things, in the order a build meets them, and three of them were
/// found by a build failing rather than designed in: the developer
/// directory `xcode-select` names must exist; the toolchain must answer
/// `swift -print-target-info` (a version string proves nothing about
/// that); under Xcode the license must be accepted *and its record
/// readable* — a sandboxed `xcodebuild` reads
/// `/Library/Preferences/com.apple.dt.Xcode.plist` and treats "cannot
/// read" as "not accepted"; and the SDK `xcrun` would inject must exist.
/// On Linux this arm reports the provider as unavailable on the platform
/// and stops — a missing-toolchain failure there would send the user to
/// install a Swift that this provider would not use.
#[cfg(feature = "research-swift-provider")]
fn doctor_swift_provider(required: bool) -> bool {
    if !cfg!(target_os = "macos") {
        if required {
            println!(
                "[FAIL] provider: swift resolves an Xcode or Command Line Tools toolchain and \
                 runs only on macOS — on this platform use `provider = \"nix\"` or \
                 `provider = \"flox\"` with the swift package (closure tier)"
            );
            return false;
        }
        println!("[INFO] provider: swift is macOS-only; not checked on this platform");
        return true;
    }
    let developer_dir = std::process::Command::new("xcode-select")
        .arg("-p")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let Some(developer_dir) = developer_dir else {
        let level = if required { "FAIL" } else { "WARN" };
        println!(
            "[{level}] provider: no developer directory is selected — install Xcode or the \
             Command Line Tools (`xcode-select --install`), then `sudo xcode-select -s <dir>`"
        );
        return !required;
    };
    if !std::path::Path::new(&developer_dir).is_dir() {
        println!(
            "[FAIL] provider: xcode-select names {developer_dir}, which does not exist — \
             `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer` (or the \
             Command Line Tools path) to correct the selection"
        );
        return false;
    }
    let is_xcode = developer_dir.ends_with("Xcode.app/Contents/Developer")
        || developer_dir.contains(".app/Contents/Developer");
    let flavor = if is_xcode {
        "Xcode"
    } else {
        "Command Line Tools"
    };

    let target_info_ok = std::process::Command::new("swift")
        .arg("-print-target-info")
        .output()
        .is_ok_and(|o| o.status.success());
    if !target_info_ok {
        println!(
            "[FAIL] provider: {flavor} at {developer_dir} is selected, but `swift \
             -print-target-info` does not run — the toolchain is incomplete or its first \
             launch is pending; open Xcode once, or reinstall the Command Line Tools"
        );
        return false;
    }
    let version = std::process::Command::new("swift")
        .arg("--version")
        .output()
        .ok()
        .map(|o| {
            let text = String::from_utf8_lossy(&o.stderr).into_owned()
                + &String::from_utf8_lossy(&o.stdout);
            text.lines()
                .find(|l| l.contains("Swift version"))
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    println!("[OK]   provider: {flavor} at {developer_dir}; {version}");

    let sdk = std::process::Command::new("xcrun")
        .arg("--show-sdk-path")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    match sdk {
        Some(p) if std::path::Path::new(&p).is_dir() => println!("[OK]   provider: SDK {p}"),
        _ => {
            println!(
                "[WARN] provider: `xcrun --show-sdk-path` names no usable SDK — builds that \
                 need one will fail inside the sandbox with the policy visible in \
                 `policy --render`"
            );
        }
    }

    if is_xcode {
        let record = devcroft::provider::swift::XCODE_LICENSE_RECORD;
        let accepted = std::process::Command::new("xcodebuild")
            .arg("-checkFirstLaunchStatus")
            .output()
            .is_ok_and(|o| o.status.success());
        let readable = std::fs::File::open(record).is_ok();
        if !accepted {
            println!(
                "[FAIL] provider: the Xcode license is not accepted, or Xcode's first launch \
                 is pending — `sudo xcodebuild -license accept` (and `sudo xcodebuild \
                 -runFirstLaunch`); a sandboxed build refuses until then"
            );
            return false;
        }
        if !readable {
            println!(
                "[FAIL] provider: the license record {record} is not readable by this user; a \
                 sandboxed xcodebuild reads it and treats unreadable as unaccepted"
            );
            return false;
        }
        println!("[OK]   provider: Xcode license accepted ({record} readable)");
    }
    true
}

/// devenv, like devbox, is a frontend over Nix: an unusable Nix is
/// reported as **devenv's own** unmet requirement rather than as a
/// suggestion to switch providers (cli spec: "Where a provider is a
/// frontend over another tool").
fn doctor_devenv_provider(required: bool) -> bool {
    let devenv_found = std::process::Command::new("devenv")
        .arg("version")
        .output()
        .ok()
        .filter(|out| out.status.success());
    let Some(out) = devenv_found else {
        if required {
            println!(
                "[FAIL] provider: devenv not found on PATH, but this project declares \
                 `provider = \"devenv\"` — install it from https://devenv.sh/getting-started/"
            );
            return false;
        }
        println!(
            "[WARN] provider: devenv not found on PATH — only needed for projects with \
             `provider = \"devenv\"`"
        );
        return true;
    };
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();

    // `nix eval --expr 1`, the same capability probe the nix and devbox
    // checks settled on: a version string proves the binary exists and
    // nothing about whether it can evaluate.
    let nix_usable = std::process::Command::new("nix")
        .arg("eval")
        .arg("--expr")
        .arg("1")
        .output()
        .is_ok_and(|o| o.status.success());
    if nix_usable {
        println!("[PASS] provider: devenv found ({version}), nix usable");
        true
    } else if required {
        println!(
            "[FAIL] provider: devenv found ({version}) but Nix is not usable — devenv is a \
             frontend over Nix and cannot resolve packages without it; install it from \
             https://nixos.org/download"
        );
        false
    } else {
        println!(
            "[WARN] provider: devenv found ({version}) but Nix is not usable — needed only if \
             a project declares `provider = \"devenv\"`"
        );
        true
    }
}

fn doctor_ssh_config() {
    match ssh_config_path() {
        Ok(path) => {
            if devcroft::ssh::ssh_config_is_installed(&path) {
                println!(
                    "[PASS] ssh-config: managed block present in {}",
                    path.display()
                );
            } else {
                println!(
                    "[WARN] ssh-config: no devcroft managed block in {} — run `devcroft ssh-config --write`",
                    path.display()
                );
            }
        }
        Err(e) => println!("[WARN] ssh-config: {e}"),
    }
}

/// Informational only (never fails `doctor`): a manifest not being
/// discoverable from `cwd` just means this check doesn't apply here, not
/// that anything is wrong.
/// `add-session-locale` D7: the locale this project's sessions start with,
/// as `up` last recorded it, or a manifest value `up` would refuse.
fn doctor_session_locale(manifest: &devcroft::config::Manifest) {
    if let Err(e) = devcroft::locale::check_manifest(manifest) {
        println!("[FAIL] locale: {e}");
        return;
    }
    let recorded = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten())
        .and_then(|meta| meta.session_locale);
    match recorded {
        Some(locale) if locale.reason.is_some() => println!(
            "[WARN] locale: {locale}; set [env] vars LANG to a locale the environment provides"
        ),
        Some(locale) => println!("[PASS] locale: {locale}"),
        None => println!(
            "[INFO] locale: not recorded for '{}'; `devcroft up` resolves it",
            manifest.sandbox.name
        ),
    }
}

fn doctor_manifest_degradation() {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Ok(manifest_path) = devcroft::config::discover(&cwd) else {
        println!(
            "[INFO] manifest: no devcroft.toml found from here; skipping the degraded-capability check"
        );
        return;
    };
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return;
    };
    let Ok((manifest, _warnings)) = devcroft::config::parse(&text) else {
        println!(
            "[WARN] manifest: {} did not parse; run `devcroft up` to see the full error",
            manifest_path.display()
        );
        return;
    };
    doctor_session_locale(&manifest);
    let compiled = devcroft::policy::compile(&manifest);
    let degraded = devcroft::policy::detect_degraded(&compiled);
    if degraded.is_empty() {
        println!(
            "[PASS] manifest: no degraded capabilities for {} on this host",
            manifest_path.display()
        );
    } else {
        for d in degraded {
            println!("[WARN] manifest: {d}");
        }
    }
}

/// `devcroft up [name] [--recreate] [--yes]` (lifecycle spec's "Idempotent
/// up" requirement, task 7.2): unlike auto-up, this is the explicit,
/// first-class command — it requires an actual project root (a manifest
/// discoverable from cwd, matching `name` if given), since there's no
/// session it can fall back to failing later the way auto-up can.
/// `--recreate` is destructive (tears down and re-resolves everything),
/// so it follows the same non-interactive-safety rule as `rm`.
/// One warning, after a successful `up`, when resolving the environment
/// executed a hook the project defines (`fix-provisioning-hooks`).
///
/// Provider resolution runs host-side, before any restriction exists,
/// with this user's own network and filesystem access. The two-phase
/// rule justifies trusting that phase on the grounds it runs "pinned
/// tooling from a lockfile, not project code" — and for a flox
/// environment with `[hook].on-activate`, that is not what happened.
/// Measured against flox 1.14.0: no `flox activate` mode suppresses the
/// hook, so devcroft cannot prevent this and says so instead.
///
/// Read back from `meta.json` rather than returned from `up`: the fact
/// belongs to the resolution, `up`'s return type is compared by value in
/// dozens of tests, and recording it means `status` can answer the same
/// question later without re-resolving.
///
/// Not printed when no hook ran — a warning that always fires is one
/// people stop reading.
fn warn_if_activation_hook_ran(manifest: &devcroft::config::Manifest) {
    let Ok(paths) = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name) else {
        return;
    };
    let ran = devcroft::lifecycle::read_meta(&paths.meta)
        .ok()
        .flatten()
        .is_some_and(|m| m.ran_activation_hook);
    if !ran {
        return;
    }
    eprintln!(
        "devcroft: warning: provider '{}' ran this project's activation hook on the host \
         while resolving the environment — outside the sandbox, with your own network and \
         filesystem access. devcroft cannot capture this provider's environment without \
         running it. Treat `devcroft up` on a repository you have not read as running its \
         code.",
        manifest.env.provider
    );
}

/// What the activation script ran under, once at `up`, when it ran
/// (`sandbox-provisioning` task 30; env-provider spec, "Provisioning
/// confinement is claimed at its actual strength"). This replaced the
/// warning above as the line `up` prints about project shell: no provider
/// runs a hook on the host any more, so that one cannot fire, and is kept
/// only as the guard for a provider that would.
fn print_provisioning_reach(manifest: &devcroft::config::Manifest) {
    let Ok(paths) = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name) else {
        return;
    };
    let ran = devcroft::lifecycle::read_meta(&paths.meta)
        .ok()
        .flatten()
        .is_some_and(|m| m.activation_provisioned);
    if !ran {
        return;
    }
    let allow = &manifest.provisioning.network.allow;
    let network = if allow.is_empty() {
        "no network".to_string()
    } else {
        format!("a network of {} only", allow.join(", "))
    };
    let resolution = match devcroft::provider::ProviderKind::from_name(&manifest.env.provider) {
        Ok(kind) if kind.resolution_reach().confined => {
            "Resolution ran confined too, under the materialization policy"
        }
        _ => "Resolution itself ran host-side",
    };
    println!(
        "devcroft: provisioning: the activation script ran inside the sandbox, under its \
         filesystem policy and {network}, at the process tier: accident protection, not a \
         boundary for code written to escape. {resolution}; `devcroft policy --render` shows \
         what each reached."
    );
}

/// The guarantee tier, printed once at `up` and on every `status`
/// (`docs/decisions.md` §1: "the tier is always visible in `status` and
/// once at `up`", and devcroft "does not market two different guarantees
/// under one word").
///
/// Unlike [`warn_if_activation_hook_ran`], this prints for every provider
/// including the closure ones. The rule it serves is comparison — two
/// sandboxes should be tellable apart without reading documentation — and
/// a line that appeared only for the weaker tier would make its absence
/// the signal, which is exactly the thing that goes unnoticed.
fn print_tier(provider: &str) {
    let Ok(kind) = devcroft::provider::ProviderKind::from_name(provider) else {
        return;
    };
    println!("devcroft: guarantee: {}", kind.tier().describe());
    if let Some(reason) = kind.native() {
        println!("devcroft: native mode ({provider}): {reason}");
    }
}

/// The `swift` provider puts a wrapper ahead of the toolchain's `swift`
/// on the sandbox's `PATH` (`provider::swift::ProviderDirs::write_shim`).
/// Said at `up`, once, in the same breath as the tier: a wrapper a user
/// discovers with `which swift` is a surprise, and a surprise about what
/// runs their build is the kind this project refuses to leave silent.
/// The note names the file so the reader can open it — it is a
/// twelve-line shell script — and the two flags, so nobody has to.
#[cfg(feature = "research-swift-provider")]
fn print_swift_shim_note(provider: &str, project_root: &std::path::Path) {
    if provider != "swift" {
        return;
    }
    let shim = devcroft::provider::swift::ProviderDirs::shim_path(project_root);
    let shown = shim
        .strip_prefix(project_root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| shim.display().to_string());
    println!(
        "devcroft: swift: `swift build|run|test|package` go through {shown}, which adds \
         --disable-sandbox (SwiftPM's own Seatbelt cannot nest inside devcroft's) and \
         --cache-path (its package cache, otherwise ~/Library/Caches); every other \
         invocation reaches the toolchain unchanged"
    );
}

/// Extracts `--name <value>`, returning the value and the remaining args.
///
/// **An override, not a selector**, and the distinction is the whole point.
/// The positional `[name]` every command already takes *selects* an existing
/// sandbox and must match the manifest it discovers. `--name` *renames* this
/// project's sandbox for this invocation, so the manifest deliberately does
/// not have to agree.
///
/// It exists because the committed manifest is exactly what makes fan-out
/// break: two git worktrees of one repository share a `devcroft.toml`, and
/// therefore a sandbox name. Without a way to say otherwise, the
/// project-root check in `up` would be a refusal with no remedy
/// (`add-agent-workload` task group 1).
fn take_name_override(args: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut name = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--name" {
            let Some(v) = it.next() else {
                return Err("--name requires a value".to_string());
            };
            if !devcroft::config::is_valid_name(v) {
                return Err(format!(
                    "--name {v:?} is not a valid sandbox name; try {:?}",
                    devcroft::config::slugify(v)
                ));
            }
            name = Some(v.clone());
        } else if let Some(v) = a.strip_prefix("--name=") {
            if !devcroft::config::is_valid_name(v) {
                return Err(format!(
                    "--name {v:?} is not a valid sandbox name; try {:?}",
                    devcroft::config::slugify(v)
                ));
            }
            name = Some(v.to_string());
        } else {
            rest.push(a.clone());
        }
    }
    Ok((name, rest))
}

/// Extracts `--tools <dir>`: a tooling layer for this invocation, in place of
/// the user configuration's `[tools]` (`add-agent-workload` design.md
/// Decision 1). Its provider is detected from the directory
/// (`tooling::detect_provider`).
fn take_tools_flag(args: &[String]) -> Result<(Option<std::path::PathBuf>, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut tools = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--tools" {
            let Some(v) = it.next() else {
                return Err("--tools requires a directory".to_string());
            };
            tools = Some(std::path::PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("--tools=") {
            tools = Some(std::path::PathBuf::from(v));
        } else {
            rest.push(a.clone());
        }
    }
    Ok((tools, rest))
}

fn take_agent_flags(
    args: &[String],
) -> Result<(devcroft::agent_package::AgentCliFlags, Vec<String>), String> {
    let mut flags = devcroft::agent_package::AgentCliFlags::default();
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--agent" {
            let Some(v) = it.next() else {
                return Err("--agent requires a recipe name".to_string());
            };
            flags.agent = Some(v.clone());
        } else if let Some(v) = a.strip_prefix("--agent=") {
            flags.agent = Some(v.to_string());
        } else if a == "--agent-auth" {
            let Some(v) = it.next() else {
                return Err("--agent-auth requires a mode name".to_string());
            };
            flags.agent_auth = Some(v.clone());
        } else if let Some(v) = a.strip_prefix("--agent-auth=") {
            flags.agent_auth = Some(v.to_string());
        } else if a == "--no-agent" {
            flags.no_agent = true;
        } else if a == "--agent-from-config" {
            flags.agent_from_config = true;
        } else if a == "--agent-upgrade" {
            flags.agent_upgrade = true;
        } else if a == "--drop-auth-state" {
            flags.drop_auth_state = true;
        } else {
            rest.push(a.clone());
        }
    }
    Ok((flags, rest))
}

/// The user configuration and the tooling layer it asks for now: `--tools`,
/// else its `[tools]`. A configuration error is layer `config` (exit 2); a
/// layer that cannot be used is layer `provider` (exit 3).
fn select_tools_layer(
    flag: Option<&std::path::Path>,
    command: &str,
) -> Result<
    (
        devcroft::config::UserConfig,
        Option<devcroft::tooling::Layer>,
    ),
    i32,
> {
    let config = devcroft::config::load_user_config().map_err(|e| {
        eprintln!("devcroft {command}: config: {e}");
        2
    })?;
    let layer = devcroft::tooling::select(flag, &config).map_err(|e| {
        eprintln!("devcroft {command}: provider: {e}");
        3
    })?;
    Ok((config, layer))
}

/// The user's credentials this sandbox was given, one line each, on every
/// `up` including one against a sandbox already up (`credentials` spec:
/// "Exposure is disclosed exactly once, and is inspectable"; `cli` spec:
/// "Disclosure on a repeat up"). Read from `Meta`, so it names what the
/// sandbox has, not what the configuration asks for now.
fn print_credential_disclosure(manifest: &devcroft::config::Manifest) {
    let meta = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten());
    let (delivered, brokered) = meta.map(|m| (m.credentials, m.brokers)).unwrap_or_default();
    for name in delivered {
        println!(
            "devcroft: credential: {name}, an environment variable from your shell \
             ([credentials] env); every process in this sandbox can read it"
        );
    }
    // Distinct from delivery, and saying what it costs: `nono-proxy` serves
    // a route's host only through the route, so a plain `CONNECT` to it from
    // inside is refused from now on.
    for b in brokered {
        println!(
            "devcroft: credential: {}, brokered for {} ([credentials.broker]); the sandbox \
             holds a placeholder and the proxy adds the real value, so {} is reachable only \
             through ${}",
            b.env, b.host, b.host, b.endpoint_env
        );
    }
}

/// The tooling layer `up` composed in, said once (`tooling` spec: "up and
/// status name the tooling layer"); nothing when there is none. For a
/// sandbox that was already up, whether it still has the layer asked for.
fn print_tools_layer(
    manifest: &devcroft::config::Manifest,
    wanted: Option<&devcroft::tooling::Layer>,
    outcome: devcroft::lifecycle::UpOutcome,
) {
    let recorded = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten())
        .and_then(|meta| meta.tools);
    if let Some(r) = &recorded {
        println!(
            "devcroft: tools: {} ({}), on PATH after the project's",
            r.path, r.provider
        );
    }
    if outcome == devcroft::lifecycle::UpOutcome::AlreadyUp
        && let Some(reason) = devcroft::tooling::stale_reason(recorded.as_ref(), wanted)
    {
        println!("devcroft: tools: stale — {reason}; run `devcroft up --recreate` to apply it");
    }
}

struct UpVmFlags {
    vm_mode: Option<bool>,
    manifest_path: Option<std::path::PathBuf>,
    vcpus: u8,
    memory_mib: u32,
}

fn take_vm_flags(args: &[String]) -> Result<(UpVmFlags, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut vm_mode: Option<bool> = None;
    let mut manifest_path: Option<std::path::PathBuf> = None;
    let mut vcpus = devcroft::vm::DEFAULT_VM_VCPUS;
    let mut memory_mib = devcroft::vm::DEFAULT_VM_MEMORY_MIB;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--vm" {
            if vm_mode == Some(false) {
                return Err("--vm conflicts with --runtime native".to_string());
            }
            vm_mode = Some(true);
        } else if a == "--runtime" {
            let Some(v) = it.next() else {
                return Err("--runtime requires `native` or `vm`".to_string());
            };
            match v.as_str() {
                "vm" => {
                    if vm_mode == Some(false) {
                        return Err("--runtime vm conflicts with --runtime native".to_string());
                    }
                    vm_mode = Some(true);
                }
                "native" => {
                    if vm_mode == Some(true) {
                        return Err("--runtime native conflicts with --vm".to_string());
                    }
                    vm_mode = Some(false);
                }
                other => return Err(format!("--runtime {other:?}: expected `native` or `vm`")),
            }
        } else if let Some(v) = a.strip_prefix("--runtime=") {
            match v {
                "vm" => {
                    if vm_mode == Some(false) {
                        return Err("--runtime=vm conflicts with --runtime=native".to_string());
                    }
                    vm_mode = Some(true);
                }
                "native" => {
                    if vm_mode == Some(true) {
                        return Err("--runtime=native conflicts with --vm".to_string());
                    }
                    vm_mode = Some(false);
                }
                other => return Err(format!("--runtime={other:?}: expected `native` or `vm`")),
            }
        } else if a == "--vm-manifest" {
            let Some(v) = it.next() else {
                return Err("--vm-manifest requires a path".to_string());
            };
            manifest_path = Some(std::path::PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("--vm-manifest=") {
            manifest_path = Some(std::path::PathBuf::from(v));
        } else if a == "--vm-vcpus" {
            let Some(v) = it.next() else {
                return Err("--vm-vcpus requires a number (1-8)".to_string());
            };
            vcpus = v
                .parse::<u8>()
                .map_err(|_| format!("--vm-vcpus {v:?}: expected an integer 1..=8"))?;
        } else if let Some(v) = a.strip_prefix("--vm-vcpus=") {
            vcpus = v
                .parse::<u8>()
                .map_err(|_| format!("--vm-vcpus={v:?}: expected an integer 1..=8"))?;
        } else if a == "--vm-memory" {
            let Some(v) = it.next() else {
                return Err("--vm-memory requires MiB (128-4096)".to_string());
            };
            memory_mib = v
                .parse::<u32>()
                .map_err(|_| format!("--vm-memory {v:?}: expected MiB 128..=4096"))?;
        } else if let Some(v) = a.strip_prefix("--vm-memory=") {
            memory_mib = v
                .parse::<u32>()
                .map_err(|_| format!("--vm-memory={v:?}: expected MiB 128..=4096"))?;
        } else {
            rest.push(a.clone());
        }
    }
    Ok((
        UpVmFlags {
            vm_mode,
            manifest_path,
            vcpus,
            memory_mib,
        },
        rest,
    ))
}

fn vm_rollback_creation_disabled() -> bool {
    matches!(
        std::env::var("DEVCROFT_VM_ROLLBACK").ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

fn cli_up(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft up: usage: devcroft up [name] [--name <n>] [--tools <dir>] \
                         [--recreate] [--yes] [--skip-hooks] [--agent <recipe>] \
                         [--agent-auth <mode>] [--no-agent] [--agent-from-config] \
                         [--agent-upgrade] [--drop-auth-state] [--vm] \
                         [--vm-manifest <path>]";
    let (name_override, args) = match take_name_override(args) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("devcroft up: {msg}");
            return 2;
        }
    };
    let (tools_flag, args) = match take_tools_flag(&args) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("devcroft up: {msg}");
            return 2;
        }
    };
    let (agent_flags, args) = match take_agent_flags(&args) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("devcroft up: config: {msg}");
            return 2;
        }
    };
    let (vm_flags, args) = match take_vm_flags(&args) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("devcroft up: {msg}");
            return 2;
        }
    };
    let args = &args[..];
    let plan_only = args.iter().any(|a| a == "--plan");
    let recreate = args.iter().any(|a| a == "--recreate");
    let yes = args.iter().any(|a| a == "--yes");
    let skip_hooks = args.iter().any(|a| a == "--skip-hooks");
    let name_args: Vec<&String> = args
        .iter()
        .filter(|a| *a != "--plan" && *a != "--recreate" && *a != "--yes" && *a != "--skip-hooks")
        .collect();
    if name_args.len() > 1 || name_args.iter().any(|a| a.starts_with('-')) {
        eprintln!("{USAGE}");
        return 2;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft up: cannot determine current directory: {e}");
            return 1;
        }
    };
    let (manifest, project_root) = match resolve_manifest_strict_with_root(
        name_args.first().map(|s| s.as_str()),
        &cwd,
        "up",
    ) {
        Ok(v) => v,
        Err(code) => return code,
    };
    // Applied to the parsed manifest rather than threaded through every
    // caller: the sandbox name is read from `manifest.sandbox.name` by the
    // state dir, `status`/`ps`/`logs` and SSH host naming alike, so
    // overriding it here makes the override consistent by construction
    // rather than by remembering to pass it on (task 1.5).
    let manifest_sandbox_name = manifest.sandbox.name.clone();
    let manifest = match name_override {
        Some(name) => devcroft::config::Manifest {
            sandbox: devcroft::config::Sandbox { name },
            ..manifest
        },
        None => manifest,
    };

    if (recreate || agent_flags.drop_auth_state) && !yes && !stdout_is_tty() {
        eprintln!(
            "devcroft up: --recreate/--drop-auth-state is destructive; pass --yes to run non-interactively"
        );
        return 2;
    }

    if vm_flags.vm_mode == Some(true) {
        // VM mode installs no agent package. An explicit request is refused
        // rather than dropped; a configured default is reported once.
        if agent_flags.has_selector() || agent_flags.drop_auth_state {
            eprintln!(
                "devcroft up: config: --agent*, --no-agent and --drop-auth-state are not supported in VM mode; drop them or drop --vm"
            );
            return 2;
        }
        let user_config = match devcroft::config::load_user_config() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("devcroft up: {e}");
                return 2;
            }
        };
        if let Some(agent) = &user_config.agent {
            eprintln!(
                "devcroft: agent: VM mode does not install agent packages; starting without `{}`",
                agent.name
            );
        }
        let access = match vm_user_access(&project_root, user_config, true) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("devcroft up: {e}");
                return 2;
            }
        };
        // The admitted bytes are the ones used, under the chosen name.
        let manifest = devcroft::config::Manifest {
            sandbox: manifest.sandbox,
            ..access.manifest
        };
        if access.just_invalidated {
            eprintln!(
                "devcroft: approval invalidated because devcroft.toml changed; \
                 starting untrusted (run `devcroft trust` to approve again)"
            );
        }
        for what in &access.withheld {
            eprintln!(
                "devcroft: untrusted checkout: withheld {what}; run `devcroft trust` to approve"
            );
        }
        println!(
            "devcroft: bringing up opt-in VM sandbox '{}'...",
            manifest.sandbox.name
        );
        let opts = devcroft::vm::VmUpOptions {
            manifest_path: vm_flags.manifest_path,
            vcpus: vm_flags.vcpus,
            memory_mib: vm_flags.memory_mib,
            recreate,
            rollback_disabled: vm_rollback_creation_disabled(),
            network_default_allow: manifest.network.default
                == devcroft::config::NetworkDefault::Allow,
            egress_allow: manifest.network.allow.clone(),
            brokers: access.brokers,
            direct_env_vars: manifest.env.vars.clone(),
            env_forward: manifest.env.forward.clone(),
            direct_credentials: access.credentials,
            trusted_manifest_sha256: access.trusted_manifest_sha256,
        };
        return match devcroft::vm::up_vm_instance(
            &manifest.sandbox.name,
            &project_root,
            &manifest.env.provider,
            &opts,
        ) {
            Ok(outcome) => {
                let verb = if outcome.already_up {
                    "already up".to_string()
                } else if outcome.restarted {
                    format!(
                        "restarted (generation {})",
                        outcome.instance.state.instance_generation
                    )
                } else {
                    "started".to_string()
                };
                println!(
                    "devcroft: VM sandbox '{}' is {verb}.",
                    manifest.sandbox.name
                );
                let runtime_label = match outcome.instance.state.runtime_kind {
                    devcroft::vm::RuntimeKind::Vm { target, adapter } => {
                        format!(
                            "{} ({} / {}) [opt-in]",
                            "vm",
                            adapter.as_str(),
                            target.as_str()
                        )
                    }
                    devcroft::vm::RuntimeKind::Native => "native".to_string(),
                };
                println!("devcroft: runtime: {runtime_label}");
                if let Some(shell) = &outcome.instance.meta.shell {
                    println!("devcroft: shell: {shell}");
                }
                if !outcome.instance.meta.provenance.is_empty() {
                    println!(
                        "devcroft: base names by name: {}",
                        devcroft::vm::provenance_summary(&outcome.instance.meta.provenance)
                    );
                }
                println!(
                    "devcroft: selected-by: {}",
                    outcome.instance.state.selection_source.describe()
                );
                if let Some(id) = &outcome.instance.state.host_process {
                    println!("devcroft: helper pid: {}", id.pid);
                }
                if outcome.instance.meta.egress_allow.is_empty() {
                    println!("devcroft: egress-proxy: offline (network.allow is empty)");
                } else {
                    println!(
                        "devcroft: egress-proxy: host relay active (guest 127.0.0.1:{} -> host proxy.sock; allow: {})",
                        devcroft::vm::VM_GUEST_EGRESS_PROXY_PORT,
                        outcome.instance.meta.egress_allow.join(", ")
                    );
                }
                for b in &outcome.instance.meta.broker_sessions {
                    println!(
                        "devcroft: broker: {} -> {} (host {})",
                        b.env, b.endpoint, b.host
                    );
                }
                if !outcome.instance.meta.disclosed_credentials.is_empty() {
                    println!(
                        "devcroft: credentials delivered (in clear to sandbox sessions): {}",
                        outcome.instance.meta.disclosed_credentials.join(", ")
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("devcroft up: {e}");
                e.exit_code()
            }
        };
    }

    if let Ok(Some(_)) = devcroft::vm::load_vm_instance(&manifest.sandbox.name) {
        eprintln!(
            "devcroft up: config: sandbox '{}' is an existing VM instance; run `devcroft up --vm` or `devcroft rm {}` first",
            manifest.sandbox.name, manifest.sandbox.name
        );
        return 2;
    }

    // config spec: "validation succeeds but a warning is printed at
    // `up`, once". Printed before the sandbox comes up, so a grant of
    // `~/.ssh` is visible above whatever the run produces rather than
    // scrolled off underneath it.
    print_manifest_warnings(&cwd);
    print_degraded_capabilities(&manifest);

    let (user_config, tools) = match select_tools_layer(tools_flag.as_deref(), "up") {
        Ok(v) => v,
        Err(code) => return code,
    };
    if let Err(e) = agent_flags.validate(recreate, user_config.agent.as_ref()) {
        eprintln!("devcroft up: {e}");
        return e.exit_code();
    }
    let existing_agent_active = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|p| devcroft::lifecycle::read_meta(&p.meta).ok().flatten())
        .is_some_and(|m| m.agent_state != devcroft::lifecycle::AgentMetaState::Unset);
    let catalog =
        if user_config.agent.is_some() || agent_flags.has_selector() || existing_agent_active {
            match devcroft::agent_package::Catalog::load() {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("devcroft up: {e}");
                    return e.exit_code();
                }
            }
        } else {
            None
        };
    let agent_opts = catalog
        .as_ref()
        .map(|catalog| devcroft::lifecycle::UpAgentOptions {
            flags: &agent_flags,
            user_config: &user_config,
            catalog,
            cwd: &cwd,
            manifest_sandbox_name: &manifest_sandbox_name,
            materialize_opts: Default::default(),
            store: None,
            credential_opts: None,
        });

    if plan_only {
        let non_interactive_recreate_needs_yes =
            (recreate || agent_flags.drop_auth_state) && !yes && !stdout_is_tty();
        return match devcroft::lifecycle::plan_up(
            &manifest,
            &project_root,
            &devcroft::lifecycle::UpOptions {
                recreate,
                skip_hooks,
                tools: tools.as_ref(),
                credentials: &user_config.credentials,
                brokers: &user_config.brokers,
                agent: agent_opts.as_ref(),
            },
            non_interactive_recreate_needs_yes,
        ) {
            Ok(plan) => {
                print!("{}", plan.render_text());
                plan.exit_code()
            }
            Err(e) => {
                eprintln!("devcroft up: state: {e}");
                1
            }
        };
    }

    // config spec: "validation succeeds but a warning is printed at
    // `up`, once". Printed before the sandbox comes up, so a grant of
    // `~/.ssh` is visible above whatever the run produces rather than
    // scrolled off underneath it.
    print_manifest_warnings(&cwd);
    print_degraded_capabilities(&manifest);

    if (recreate || agent_flags.drop_auth_state) && !yes && !stdout_is_tty() {
        eprintln!(
            "devcroft up: --recreate/--drop-auth-state is destructive; pass --yes to run non-interactively"
        );
        return 2;
    }

    println!(
        "devcroft: bringing up sandbox '{}'...",
        manifest.sandbox.name
    );
    match devcroft::lifecycle::up(
        &manifest,
        &project_root,
        &devcroft::lifecycle::UpOptions {
            recreate,
            skip_hooks,
            tools: tools.as_ref(),
            credentials: &user_config.credentials,
            brokers: &user_config.brokers,
            agent: agent_opts.as_ref(),
        },
    ) {
        Ok(outcome) => {
            let msg = match outcome {
                devcroft::lifecycle::UpOutcome::AlreadyUp => "already up",
                devcroft::lifecycle::UpOutcome::Recovered => "recovered from stale state",
                devcroft::lifecycle::UpOutcome::Started => "started",
                devcroft::lifecycle::UpOutcome::Recreated => "recreated",
            };
            println!("devcroft: sandbox '{}' is {msg}.", manifest.sandbox.name);
            print_tier(&manifest.env.provider);
            print_tools_layer(&manifest, tools.as_ref(), outcome);
            print_credential_disclosure(&manifest);
            #[cfg(feature = "research-swift-provider")]
            print_swift_shim_note(&manifest.env.provider, &project_root);
            warn_if_activation_hook_ran(&manifest);
            if outcome == devcroft::lifecycle::UpOutcome::AlreadyUp {
                print_legacy_filesystem_notice(&manifest.sandbox.name, &project_root);
            } else {
                print_provisioning_reach(&manifest);
            }
            0
        }
        Err(e) => {
            eprintln!("devcroft up: {e}");
            up_error_code(&e)
        }
    }
}

/// `devcroft down [name]` (lifecycle spec's "Teardown" requirement):
/// stops the keeper, keeps state and the compiled policy.
fn cli_down(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft down: usage: devcroft down [name]";
    let name = match resolve_name_arg(args, USAGE, "down") {
        Ok(name) => name,
        Err(code) => return code,
    };
    match devcroft::vm::load_vm_instance(&name) {
        Ok(Some(_)) => match devcroft::vm::down_vm_instance(&name) {
            Ok(outcome) => {
                let stop_label = match outcome.classification {
                    devcroft::vm::StopClassification::Orderly => "orderly",
                    devcroft::vm::StopClassification::ForcedStop => "forced-stop",
                    devcroft::vm::StopClassification::Crash => "crash",
                    devcroft::vm::StopClassification::UnverifiedStop => "unverified-stop",
                };
                println!(
                    "devcroft: VM sandbox '{name}' is down ({stop_label}, private disk {}).",
                    if outcome.private_disk_retained {
                        "retained"
                    } else {
                        "missing"
                    }
                );
                return 0;
            }
            Err(e) => {
                eprintln!("devcroft down: {e}");
                return e.exit_code();
            }
        },
        Ok(None) => {}
        Err(e) => {
            eprintln!("devcroft down: {e}");
            return e.exit_code();
        }
    }
    match devcroft::lifecycle::down(&name) {
        Ok(()) => {
            println!("devcroft: sandbox '{name}' is down.");
            0
        }
        Err(e) => {
            eprintln!("devcroft down: {e}");
            1
        }
    }
}

/// `devcroft rm [name] [--yes]` (lifecycle spec's "Teardown" requirement):
/// stops the keeper and removes *all* state — the cli spec's "Non-
/// interactive safety" requirement's own named example of a destructive
/// operation that must refuse to run non-interactively without `--yes`.
fn cli_rm(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft rm: usage: devcroft rm [name] [--yes]";
    let yes = args.iter().any(|a| a == "--yes");
    let name_args: Vec<String> = args.iter().filter(|a| *a != "--yes").cloned().collect();
    let name = match resolve_name_arg(&name_args, USAGE, "rm") {
        Ok(name) => name,
        Err(code) => return code,
    };

    if !yes && !stdout_is_tty() {
        eprintln!(
            "devcroft rm: removing '{name}' is destructive; pass --yes to run non-interactively"
        );
        return 2;
    }

    match devcroft::vm::load_vm_instance(&name) {
        Ok(Some(_)) => match devcroft::vm::rm_vm_instance(&name) {
            Ok(_) => {
                println!("devcroft: removed all VM state for '{name}'.");
                return 0;
            }
            Err(e) => {
                eprintln!("devcroft rm: {e}");
                return e.exit_code();
            }
        },
        Ok(None) => {}
        Err(e) => {
            eprintln!("devcroft rm: {e}");
            return e.exit_code();
        }
    }

    match devcroft::lifecycle::rm(&name) {
        Ok(()) => {
            println!("devcroft: removed all state for '{name}'.");
            0
        }
        Err(e) => {
            eprintln!("devcroft rm: {e}");
            1
        }
    }
}

fn component_health_label(h: devcroft::vm::ComponentHealth) -> &'static str {
    match h {
        devcroft::vm::ComponentHealth::Healthy => "healthy",
        devcroft::vm::ComponentHealth::Unhealthy => "unhealthy",
        devcroft::vm::ComponentHealth::Stopped => "stopped",
        devcroft::vm::ComponentHealth::Unknown => "unknown",
    }
}

fn print_vm_status(st: &devcroft::vm::VmLiveStatus) {
    println!("sandbox: {}", st.instance.meta.sandbox_name);
    match st.instance.state.runtime_kind {
        devcroft::vm::RuntimeKind::Vm { target, adapter } => {
            println!(
                "runtime: vm ({} / {}) [opt-in]",
                adapter.as_str(),
                target.as_str()
            );
        }
        devcroft::vm::RuntimeKind::Native => println!("runtime: native"),
    }
    println!(
        "selected-by: {}",
        st.instance.state.selection_source.describe()
    );
    println!("generation: {}", st.instance.state.instance_generation);
    match &st.instance.meta.trusted_manifest_sha256 {
        Some(sha) => println!("trust: trusted (manifest {sha})"),
        None => println!("trust: untrusted (your credentials are withheld; `devcroft trust`)"),
    }
    match &st.instance.meta.store_disk {
        Some(disk) => println!(
            "environment: {}, store {}",
            st.instance
                .meta
                .environment
                .as_deref()
                .unwrap_or("nix flake"),
            disk.display()
        ),
        None => println!("environment: bundle toolchain (not the project's provider)"),
    }
    if let Some(shell) = &st.instance.meta.shell {
        println!("shell: {shell}");
    }
    if !st.instance.meta.provenance.is_empty() {
        println!(
            "base-names: {}",
            devcroft::vm::provenance_summary(&st.instance.meta.provenance)
        );
    }
    println!("helper: {}", component_health_label(st.health.helper));
    println!("transport: {}", component_health_label(st.health.transport));
    match (st.health.keeper, st.uptime_secs, st.session_count) {
        (devcroft::vm::ComponentHealth::Healthy, Some(uptime), Some(sessions)) => {
            println!("keeper: healthy (uptime {uptime}s, {sessions} session(s))");
        }
        _ => println!("keeper: {}", component_health_label(st.health.keeper)),
    }
    if let Some(guest_state) = st.guest_state {
        println!("guest-state-counter: {guest_state}");
    }
    println!("private-disk: {}", st.instance.meta.private_disk.display());
    if let Some(ws) = &st.instance.meta.workspace_disk {
        println!("workspace-disk: {}", ws.display());
    }
    if let Some(wl) = &st.instance.meta.workload_image {
        println!("workload-image: {}", wl.display());
    }
    match st.proxy_alive {
        Some(true) => println!(
            "egress-proxy: healthy (allow: {})",
            st.instance.meta.egress_allow.join(", ")
        ),
        Some(false) => println!(
            "egress-proxy: stopped (allow: {})",
            st.instance.meta.egress_allow.join(", ")
        ),
        None => println!("egress-proxy: disabled (offline; network.allow is empty)"),
    }
    for b in &st.instance.meta.broker_sessions {
        println!("broker: {} -> {} (host {})", b.env, b.endpoint, b.host);
    }
    if let Some(stop) = st.instance.state.last_stop {
        let label = match stop {
            devcroft::vm::StopClassification::Orderly => "orderly",
            devcroft::vm::StopClassification::ForcedStop => "forced-stop",
            devcroft::vm::StopClassification::Crash => "crash",
            devcroft::vm::StopClassification::UnverifiedStop => "unverified-stop",
        };
        println!("last-stop: {label}");
    }
}

/// `devcroft status [name]` (lifecycle spec's "Status and logs"
/// requirement): keeper health, uptime, session count, environment
/// staleness, and degraded capabilities. Needs the full manifest (for
/// degraded-capability detection), so — like `up`/`policy`/`why` — it
/// requires an actual discoverable project root, not just a name.
fn cli_status(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft status: usage: devcroft status [name | --sandbox <name>] [--json] [--next] [--wait [--timeout <secs>]]";
    let mut positional: Option<String> = None;
    let mut sandbox_flag: Option<String> = None;
    let mut json_output = false;
    let mut show_next = false;
    let mut wait = false;
    let mut timeout_secs: Option<u64> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--next" => {
                show_next = true;
                i += 1;
            }
            "--wait" => {
                wait = true;
                i += 1;
            }
            "--timeout" => {
                let Some(val) = args.get(i + 1).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                timeout_secs = Some(val);
                i += 2;
            }
            arg if arg.starts_with("--timeout=") => {
                let Ok(val) = arg["--timeout=".len()..].parse::<u64>() else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                timeout_secs = Some(val);
                i += 1;
            }
            "--sandbox" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                if sandbox_flag.is_some() {
                    eprintln!("{USAGE}");
                    return 2;
                }
                sandbox_flag = Some(val.clone());
                i += 2;
            }
            arg if arg.starts_with("--sandbox=") => {
                if sandbox_flag.is_some() {
                    eprintln!("{USAGE}");
                    return 2;
                }
                sandbox_flag = Some(arg["--sandbox=".len()..].to_string());
                i += 1;
            }
            flag if flag.starts_with('-') => {
                eprintln!("{USAGE}");
                return 2;
            }
            pos => {
                if positional.is_some() {
                    eprintln!("{USAGE}");
                    return 2;
                }
                positional = Some(pos.to_string());
                i += 1;
            }
        }
    }
    if (positional.is_some() && sandbox_flag.is_some()) || (timeout_secs.is_some() && !wait) {
        eprintln!("{USAGE}");
        return 2;
    }
    let selected_name = positional.or(sandbox_flag);
    if let Some(explicit_name) = selected_name.as_deref() {
        if !devcroft::config::is_valid_name(explicit_name) {
            eprintln!(
                "devcroft status: '{explicit_name}' is not a valid sandbox name \
                 ([a-z0-9][a-z0-9-]{{0,31}})"
            );
            return 2;
        }
        if let Ok(Some(_)) = devcroft::vm::load_vm_instance(explicit_name) {
            return match devcroft::vm::status_vm_instance(explicit_name) {
                Ok(st) => {
                    print_vm_status(&st);
                    0
                }
                Err(e) => {
                    eprintln!("devcroft status: {e}");
                    e.exit_code()
                }
            };
        }
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft status: cannot determine current directory: {e}");
            return 1;
        }
    };

    enum ResolvedStatusTarget {
        Manifest {
            manifest: Box<devcroft::config::Manifest>,
            project_root: std::path::PathBuf,
            manifest_path: std::path::PathBuf,
            manifest_sandbox_name: String,
        },
        RecordedOnly {
            sandbox_name: String,
            desired_missing: bool,
            recorded_root: Option<std::path::PathBuf>,
            reason: String,
        },
    }

    let resolved = match devcroft::agent_package::resolve_target(
        &devcroft::agent_package::TargetResolveRequest {
            sandbox: selected_name.as_deref(),
            cwd: &cwd,
            state_root: None,
        },
    ) {
        Ok(t) => ResolvedStatusTarget::Manifest {
            manifest_path: t.project_root.join(devcroft::config::MANIFEST_FILE_NAME),
            manifest: Box::new(t.manifest),
            project_root: t.project_root,
            manifest_sandbox_name: t.manifest_sandbox_name,
        },
        Err(e) => {
            // Read-only fallback when an explicit name has recorded state on
            // disk, even if the project checkout moved or devcroft.toml became
            // missing/invalid (`add-ux-diagnostics` D5).
            if let Some(name) = selected_name.as_deref()
                && devcroft::config::is_valid_name(name)
                && let Ok(paths) = devcroft::lifecycle::StatePaths::new(name)
                && (paths.meta.exists() || paths.pidfile.exists() || paths.socket.exists())
            {
                let recorded_root = devcroft::lifecycle::read_meta(&paths.meta)
                    .ok()
                    .flatten()
                    .map(|m| std::path::PathBuf::from(m.project_root));
                let desired_missing = match &recorded_root {
                    Some(root) => !root.join(devcroft::config::MANIFEST_FILE_NAME).exists(),
                    None => true,
                };
                ResolvedStatusTarget::RecordedOnly {
                    sandbox_name: name.to_string(),
                    desired_missing,
                    recorded_root,
                    reason: e.to_string(),
                }
            } else {
                eprintln!("devcroft status: {e}");
                return e.exit_code();
            }
        }
    };

    let build_once =
        || -> Result<devcroft::lifecycle::StatusView, devcroft::lifecycle::StatusError> {
            match &resolved {
                ResolvedStatusTarget::Manifest {
                    manifest,
                    project_root,
                    manifest_path,
                    manifest_sandbox_name,
                } => {
                    let input = devcroft::lifecycle::DesiredManifestInput::Present {
                        manifest,
                        project_root,
                        manifest_path,
                        manifest_sandbox_name,
                    };
                    devcroft::lifecycle::status_view(&manifest.sandbox.name, input, &cwd)
                }
                ResolvedStatusTarget::RecordedOnly {
                    sandbox_name,
                    desired_missing,
                    recorded_root,
                    reason,
                } => {
                    let input = if *desired_missing {
                        devcroft::lifecycle::DesiredManifestInput::Missing {
                            reason: reason.clone(),
                        }
                    } else {
                        devcroft::lifecycle::DesiredManifestInput::Invalid {
                            project_root: recorded_root.as_deref(),
                            reason: reason.clone(),
                        }
                    };
                    devcroft::lifecycle::status_view(sandbox_name, input, &cwd)
                }
            }
        };

    if let Ok(Some(_)) = devcroft::vm::load_vm_instance(&manifest.sandbox.name) {
        return match devcroft::vm::status_vm_instance(&manifest.sandbox.name) {
            Ok(st) => {
                print_vm_status(&st);
                0
            }
            Err(e) => {
                eprintln!("devcroft status: {e}");
                e.exit_code()
            }
        };
    }

    match devcroft::lifecycle::status(&manifest) {
        Ok(s) => {
            print_status(&s, &manifest.env.provider);
            if matches!(s.keeper, devcroft::lifecycle::KeeperStatus::Healthy { .. }) {
                print_legacy_filesystem_notice(&manifest.sandbox.name, &project_root);
            }
        }
    } else {
        match build_once() {
            Ok(v) => (v, 0),
            Err(e) => {
                eprintln!("devcroft status: {e}");
                return match e {
                    devcroft::lifecycle::StatusError::State(_) => 1,
                    devcroft::lifecycle::StatusError::Keeper(_) => 5,
                };
            }
        }
    };

    if show_next {
        view.next_steps = Some(devcroft::lifecycle::recommend_next_steps(&view));
    }

    if json_output {
        match serde_json::to_string_pretty(&view) {
            Ok(text) => {
                println!("{text}");
                return exit_code;
            }
            Err(e) => {
                eprintln!("devcroft status: state: serializing JSON: {e}");
                return 1;
            }
        }
    }

    print_status_view(&view);
    if let Some(wait_summary) = &view.wait {
        println!(
            "wait: {} ({}ms) — {}",
            wait_summary.outcome, wait_summary.elapsed_ms, wait_summary.detail
        );
    }
    if let Some(steps) = &view.next_steps {
        println!("next:");
        for step in steps {
            println!("  [{}] `{}` — {}", step.safety, step.command, step.reason);
        }
    }
    if view.observed.keeper.state == "healthy"
        && let Some(project_root) = healthy_project_root
    {
        print_legacy_filesystem_notice(&view.sandbox, project_root);
    }
    exit_code
}

fn print_status_view(v: &devcroft::lifecycle::StatusView) {
    println!("sandbox: {}", v.sandbox);

    // Guarantee tier: prefer the recorded generation's provider so editing
    // devcroft.toml does not mislabel a running generation's tier; fall back
    // to desired.provider for sandboxes without a recorded provider.
    let active_provider = v
        .recorded
        .provider
        .as_deref()
        .or(v.desired.provider.as_deref());
    if let Some(prov) = active_provider
        && let Ok(kind) = devcroft::provider::ProviderKind::from_name(prov)
    {
        println!("guarantee: {}", kind.tier().describe());
        if let Some(reason) = kind.native() {
            println!("native mode: {reason}");
        }
    }
    if let (Some(rec_p), Some(des_p)) = (
        v.recorded.provider.as_deref(),
        v.desired.provider.as_deref(),
    ) && rec_p != des_p
    {
        println!(
            "provider: recorded={rec_p}, manifest={des_p} (run `devcroft up --recreate` to switch)"
        );
    }

    if v.desired.state != "present"
        && let Some(err) = &v.desired.error
    {
        println!("manifest: {} — {err}", v.desired.state);
    }
    if v.recorded.state == "unreadable"
        && let Some(err) = &v.recorded.error
    {
        println!("recorded: unreadable — {err}");
    }

    match v.observed.keeper.state {
        "not_running" => println!("keeper: not running"),
        "stale" => println!(
            "keeper: stale (dead pid or unresponsive socket) — run `devcroft up` to recover"
        ),
        "healthy" => println!(
            "keeper: healthy (uptime {}s, {} session(s))",
            v.observed.keeper.uptime_secs.unwrap_or(0),
            v.observed.keeper.session_count.unwrap_or(0)
        ),
        _ => println!(
            "keeper: unknown — {}",
            v.observed.keeper.error.as_deref().unwrap_or("probe failed")
        ),
    }

    match v.observed.attention.state {
        "raised" => {
            let msg = v.observed.attention.message.as_deref().unwrap_or("");
            let at = v.observed.attention.reported_at_unix.unwrap_or(0);
            println!(
                "attention: {} (reported {} ago)",
                devcroft::fleet::report::escape(msg),
                ago(devcroft::fleet::report::now_unix(), at)
            );
        }
        "none" => {}
        _ => println!(
            "attention: unknown — {}",
            v.observed
                .attention
                .error
                .as_deref()
                .unwrap_or("unreadable")
        ),
    }

    match v.observed.env_drift.state {
        "stale" => {
            let what = v
                .observed
                .env_drift
                .detail
                .as_deref()
                .unwrap_or("environment definition");
            println!(
                "env: stale — the {what} changed since the last `up`; run `devcroft up --recreate`"
            );
        }
        "fresh" => println!("env: fresh"),
        _ => println!("env: unknown"),
    }

    match v.recorded.isolation.as_deref() {
        Some(iso) => println!("isolation: {iso}"),
        None => println!("isolation: unknown (no successful `up` yet)"),
    }

    match v.recorded.trust_state {
        Some("trusted") => println!("trust: trusted"),
        Some("untrusted") => println!("trust: untrusted"),
        _ if v.recorded.isolation.is_some() => println!("trust: unrecorded (legacy generation)"),
        _ => {}
    }

    if let Some(rec_hash) = &v.recorded.manifest_sha256 {
        let match_note = match v.observed.manifest_drift.state {
            "matches" => " (matches disk)",
            "changed" if v.recorded.trust_state == Some("trusted") => {
                " (CHANGED on disk; running sessions are NOT revoked — run `devcroft down && devcroft up` or `devcroft trust && devcroft up --recreate`)"
            }
            "changed" => " (changed on disk)",
            _ => " (current disk file unreadable)",
        };
        println!("manifest.sha256: {rec_hash}{match_note}");
    }
    if let Some(vis) = &v.recorded.manifest_visibility {
        println!("manifest.visibility: {vis}");
    }
    if !v.recorded.not_applied.is_empty() {
        println!("not_applied:");
        for na in &v.recorded.not_applied {
            println!("  {} ({})", na.key, na.summary);
        }
    }

    match (&v.recorded.sandbox_identity, &v.recorded.isolation) {
        (Some(id), _) => println!("identity: {id}"),
        (None, Some(_)) => println!(
            "identity: legacy (the user's uid and name; `devcroft up --recreate` starts the \
             sandbox with its own)"
        ),
        (None, None) => {}
    }

    match (&v.recorded.session_locale, &v.recorded.isolation) {
        (Some(locale), _) => println!("locale: {locale}"),
        (None, Some(_)) => println!(
            "locale: not recorded (brought up before devcroft resolved one; \
             `devcroft up --recreate` resolves it)"
        ),
        (None, None) => {}
    }

    let installed = devcroft::runtime::GENERATION;
    match v.recorded.runtime_generation {
        Some(g) if g == installed => println!("runtime: generation {g}"),
        Some(g) => println!(
            "runtime: generation {g} (the installed devcroft embeds {installed}; \
             sessions keep {g} until `devcroft up --recreate`)"
        ),
        None => println!(
            "runtime: not recorded (the installed devcroft embeds generation {installed}; \
             `devcroft up --recreate` starts the sandbox with it)"
        ),
    }

    if v.recorded.runtime_shell {
        println!(
            "shell: {}",
            devcroft::runtime::layer::runtime_shell_notice()
        );
    }

    match &v.recorded.base_runtime {
        Some(br) => {
            let counts = br
                .counts
                .iter()
                .map(|(k, n)| format!("{k} {n}"))
                .collect::<Vec<_>>()
                .join(", ");
            println!("base runtime: {counts} (`policy --render` lists each)");
            for e in &br.host_entries {
                let what = if e.lookup == devcroft::runtime::provenance::BY_NAME {
                    format!("{} (by name)", e.name)
                } else {
                    e.lookup.clone()
                };
                println!("  host: {what} → {}", e.path);
            }
        }
        None => println!("base runtime: not recorded (run `devcroft up` to record it)"),
    }

    if v.observed.services.state != "none" {
        for svc in &v.observed.services.entries {
            let readiness = match svc.readiness {
                "ready" => ", ready",
                "not_ready" => ", not ready",
                _ => "",
            };
            match svc.pid {
                Some(pid) if svc.health == "running" => {
                    println!(
                        "service {}: {} pid={pid}{readiness}",
                        svc.name, svc.health_label
                    );
                }
                _ => println!("service {}: {}{readiness}", svc.name, svc.health_label),
            }
        }
        if let Some(err) = &v.observed.services.supervisor_error {
            println!("services: {err} — see `devcroft logs` for output");
        }
        let failed = v
            .observed
            .services
            .entries
            .iter()
            .filter(|s| matches!(s.health, "failed" | "skipped" | "not_started"))
            .count();
        if failed > 0 {
            println!("services: {failed} failed — see `devcroft logs` for output");
        }
    }

    let running = v.observed.keeper.state == "healthy";
    for a in &v.recorded.allocations {
        if running {
            println!("port {}={} (service {})", a.var, a.port, a.service);
        } else {
            println!(
                "port {}={} (service {}): recorded for this sandbox; nothing is \
                 listening while it is down",
                a.var, a.port, a.service
            );
        }
    }
    if v.recorded.topology != "unknown" {
        println!("network.topology: {}", v.recorded.topology);
    }
    for ep in &v.recorded.endpoints {
        let mut details = vec![
            format!("source={}", ep.source),
            format!("reachability={}", ep.reachability),
            format!("listener={}", ep.listener),
        ];
        if let Some(svc) = &ep.service {
            details.push(format!("service={svc}"));
        }
        if let Some(readiness) = ep.service_readiness {
            details.push(format!("readiness={readiness}"));
        }
        if let Some(hint) = &ep.tunnel_hint {
            details.push(format!("tunnel=`{hint}`"));
        }
        println!("endpoint port {}: {}", ep.port, details.join(", "));
    }

    match &v.desired.degraded_capabilities {
        Some(list) if list.is_empty() => println!("policy: no degraded capabilities on this host"),
        Some(list) => {
            for d in list {
                println!("policy: {}", d.summary);
            }
        }
        None => println!("policy: unknown (current manifest unavailable)"),
    }

    if let Some(agent) = &v.recorded.agent {
        match agent.state {
            "disabled" => println!("agent: disabled (--no-agent)"),
            "selected" => {
                println!(
                    "agent: {} {} ({}, selected={}, auth={}, tier=artifact)",
                    agent.recipe.as_deref().unwrap_or(""),
                    agent.resolved_version.as_deref().unwrap_or(""),
                    agent.source.as_deref().unwrap_or(""),
                    agent.selection_provenance.as_deref().unwrap_or(""),
                    agent.auth_mode.as_deref().unwrap_or(""),
                );
                if let Some(st) = &v.observed.agent_drift {
                    if st.stale {
                        println!(
                            "agent: stale — recipe changed; run `{}`",
                            st.upgrade_command
                        );
                    } else if st.recipe_removed {
                        println!(
                            "agent: recorded recipe {} ({}) is no longer shipped in this catalog",
                            agent.recipe.as_deref().unwrap_or(""),
                            agent.resolved_version.as_deref().unwrap_or(""),
                        );
                    }
                    if st.default_differs {
                        println!(
                            "agent: global [agent] default differs; run `{}` to adopt",
                            st.adopt_default_command
                        );
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(r) = &v.recorded.tools {
        println!(
            "tools: {} ({}), on PATH after the project's",
            r.path, r.provider
        );
        if !r.shadowed.is_empty() {
            println!(
                "tools: shadowed by the project's PATH: {}",
                r.shadowed.join(", ")
            );
        }
    }
    if let Some(td) = &v.observed.tools_drift {
        match td.state {
            "stale" => println!(
                "tools: stale — {}; run `devcroft up --recreate`",
                td.detail.as_deref().unwrap_or("changed")
            ),
            "unknown" => println!(
                "tools: unknown — {}",
                td.detail.as_deref().unwrap_or("unreadable")
            ),
            _ => {}
        }
    }

    if let Some(brew) = &v.recorded.brew {
        println!(
            "brew: personal layer at {}, not part of the project environment and not \
             restored by `devcroft up --recreate`",
            brew.prefix
        );
        if brew.kegs.is_empty() {
            println!("brew: nothing installed");
        }
        for keg in &brew.kegs {
            println!(
                "brew: {} {} (installed by: {})",
                devcroft::fleet::report::escape(&keg.name),
                devcroft::fleet::report::escape(&keg.version),
                keg.installed_by
            );
        }
    }

    if let Some(pins) = &v.observed.pins {
        let noun = if pins.provider == "mise" {
            "mise tool"
        } else {
            "pixi package"
        };
        if pins.state == "ok" {
            for e in &pins.entries {
                println!("{noun} {}: pin: {}", e.name, e.pin);
            }
            if let Some(bytes) = pins.bytes_pinned_count {
                println!("{noun}s pinned by bytes: {bytes}");
            }
        } else if let Some(err) = &pins.error {
            println!("{noun} pins unknown: {err}");
        }
    }
}

/// How the lock pins each mise tool (`add-confined-materialization` C7), for
/// `status` and `policy --render`, from the project's files. Nothing for
/// another provider; one line naming the error when the lock can't be read.
/// mise lists every tool (`mise tool <name>: pin: <level>`). pixi lists each
/// `version` package by name and counts the rest, since an environment
/// easily holds dozens of Conda packages.
fn print_pins(manifest: &devcroft::config::Manifest, cwd: &std::path::Path, lead: &str, sep: &str) {
    let provider = manifest.env.provider.as_str();
    if !matches!(provider, "mise" | "pixi") {
        return;
    }
    // The sandbox's own project, as `up` recorded it, so `status <name>`
    // from elsewhere reads the right lock; else the project here.
    let recorded = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten())
        .map(|meta| std::path::PathBuf::from(meta.project_root));
    let root = recorded.unwrap_or_else(|| {
        devcroft::config::discover(cwd)
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| cwd.to_path_buf())
    });
    let (pins, noun) = match provider {
        "mise" => (devcroft::provider::mise_pins(&root), "mise tool"),
        _ => (devcroft::provider::pixi_pins(&root), "pixi package"),
    };
    match pins {
        Ok(pins) if provider == "mise" => {
            for (tool, pin) in pins {
                println!("{lead}{noun} {tool}{sep}{}", pin.as_str());
            }
        }
        Ok(pins) => {
            let bytes = pins
                .iter()
                .filter(|(_, p)| *p == devcroft::provider::Pin::Bytes)
                .count();
            for (name, pin) in pins
                .iter()
                .filter(|(_, p)| *p == devcroft::provider::Pin::Version)
            {
                println!("{lead}{noun} {name}{sep}{}", pin.as_str());
            }
            println!("{lead}{noun}s pinned by bytes: {bytes}");
        }
        Err(e) => println!("{lead}{noun} pins unknown: {e}"),
    }
}

/// The tooling layer in `status`: which, what the project's `PATH` shadows in
/// it, and whether it is stale. A layer from the user configuration is
/// compared against the configuration as it reads now; one given with
/// `--tools` only against itself. Nothing when there is no layer and none is
/// configured.
fn print_tools_status(manifest: &devcroft::config::Manifest) {
    let recorded = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten())
        .and_then(|meta| meta.tools);
    let wanted = match &recorded {
        Some(r) if r.source == devcroft::tooling::Source::Flag.as_str() => {
            Ok(devcroft::tooling::recorded_layer(r))
        }
        _ => devcroft::config::load_user_config()
            .map_err(|e| e.to_string())
            .and_then(|config| devcroft::tooling::select(None, &config).map_err(|e| e.to_string())),
    };
    if let Some(r) = &recorded {
        println!(
            "tools: {} ({}), on PATH after the project's",
            r.path, r.provider
        );
        if !r.shadowed.is_empty() {
            println!(
                "tools: shadowed by the project's PATH: {}",
                r.shadowed.join(", ")
            );
        }
    }
    match wanted {
        Ok(wanted) => {
            if let Some(reason) =
                devcroft::tooling::stale_reason(recorded.as_ref(), wanted.as_ref())
            {
                println!("tools: stale — {reason}; run `devcroft up --recreate`");
            }
        }
        Err(e) => println!("tools: unknown — {e}"),
    }
}

/// The brew layer in `status` (`add-brew-package-layer` task 4.10): the
/// prefix and the formulae in it, labeled as personal and not restored on
/// recreate. Names come from directory names the session can create, so
/// they are escaped. The origin is "a lifecycle hook" only for kegs `up`
/// recorded in the state directory (task 4.11), else "unknown". Nothing for
/// a sandbox without a prefix.
fn print_brew_status(manifest: &devcroft::config::Manifest) {
    let Some(prefix) = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten())
        .and_then(|meta| meta.brew_prefix)
    else {
        return;
    };
    let kegs = devcroft::brew_prefix::installed(std::path::Path::new(&prefix));
    let by_hook = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .map(|paths| {
            devcroft::brew_prefix::read_hook_record(
                &paths.root.join(devcroft::brew_prefix::HOOK_RECORD),
            )
        })
        .unwrap_or_default();
    println!(
        "brew: personal layer at {prefix}, not part of the project environment and not \
         restored by `devcroft up --recreate`"
    );
    if kegs.is_empty() {
        println!("brew: nothing installed");
    }
    for keg in kegs {
        let origin = if by_hook.contains(&keg) {
            "a lifecycle hook"
        } else {
            "unknown"
        };
        println!(
            "brew: {} {} (installed by: {origin})",
            devcroft::fleet::report::escape(&keg.0),
            devcroft::fleet::report::escape(&keg.1)
        );
    }
}

fn print_status(s: &devcroft::lifecycle::SandboxStatus, provider: &str) {
    println!("sandbox: {}", s.name);
    if let Ok(kind) = devcroft::provider::ProviderKind::from_name(provider) {
        println!("guarantee: {}", kind.tier().describe());
        if let Some(reason) = kind.native() {
            println!("native mode: {reason}");
        }
    }
    match &s.keeper {
        devcroft::lifecycle::KeeperStatus::None => println!("keeper: not running"),
        devcroft::lifecycle::KeeperStatus::Stale => {
            println!(
                "keeper: stale (dead pid or unresponsive socket) — run `devcroft up` to recover"
            )
        }
        devcroft::lifecycle::KeeperStatus::Healthy {
            uptime_secs,
            session_count,
        } => println!("keeper: healthy (uptime {uptime_secs}s, {session_count} session(s))"),
    }
    // Its own line, beside the keeper's rather than instead of it: waiting
    // on a human is a healthy sandbox's normal state (`agent-attention`).
    // The message is the agent's, escaped so it cannot drive the terminal.
    match &s.attention {
        Ok(Some(note)) => println!(
            "attention: {} (reported {} ago)",
            devcroft::fleet::report::escape(&note.message),
            ago(devcroft::fleet::report::now_unix(), note.at_unix)
        ),
        Ok(None) => {}
        Err(e) => println!("attention: unknown — {e}"),
    }
    match s.env_stale {
        Some(true) => {
            let what = match provider {
                "nix" => "flake",
                "mise" => "mise.toml/.mise.toml or a consumed input",
                "pixi" => "pixi manifest, lock, config or an activation script",
                "devbox" => "devbox.json/devbox.lock",
                "devenv" => "devenv definition",
                "swift" => "Swift package",
                _ => "flox manifest",
            };
            println!(
                "env: stale — the {what} changed since the last `up`; run `devcroft up --recreate`"
            )
        }
        Some(false) => println!("env: fresh"),
        None => println!("env: unknown"),
    }
    // add-hardened-tier: `resolved_backend` is "process" for the process
    // tier, or "<backend>/<platform>" (e.g. "gvisor/systrap") for the
    // hardened tier — printed as `isolation: hardened (gvisor/systrap)`
    // per that change's spec scenario, `isolation: process` otherwise.
    match s.isolation.as_deref() {
        Some("process") => println!("isolation: process"),
        Some(backend) => println!("isolation: hardened ({backend})"),
        None => println!("isolation: unknown (no successful `up` yet)"),
    }
    // `add-manifest-approval`: trust state, recorded/current hash, unapplied keys,
    // and manifest visibility inside the sandbox.
    match s.trust_state {
        Some(devcroft::trust::TrustState::Trusted) => println!("trust: trusted"),
        Some(devcroft::trust::TrustState::Untrusted) => println!("trust: untrusted"),
        None if s.isolation.is_some() => println!("trust: unrecorded (legacy generation)"),
        None => {}
    }
    if let Some(rec_hash) = &s.manifest_sha256 {
        let match_note = match s.manifest_matches_disk {
            Some(true) => " (matches disk)",
            Some(false) if s.trust_state == Some(devcroft::trust::TrustState::Trusted) => {
                " (CHANGED on disk; running sessions are NOT revoked — run `devcroft down && devcroft up` or `devcroft trust && devcroft up --recreate`)"
            }
            Some(false) => " (changed on disk)",
            None => " (current disk file unreadable)",
        };
        println!("manifest.sha256: {rec_hash}{match_note}");
    }
    if let Some(vis) = &s.manifest_visibility {
        println!("manifest.visibility: {vis}");
    }
    if !s.not_applied.is_empty() {
        println!("not_applied:");
        for na in &s.not_applied {
            println!("  {} ({})", na.key, na.summary);
        }
    }
    match (&s.sandbox_identity, &s.isolation) {
        (Some(id), _) => println!("identity: {id}"),
        (None, Some(_)) => println!(
            "identity: legacy (the user's uid and name; `devcroft up --recreate` starts the \
             sandbox with its own)"
        ),
        (None, None) => {}
    }
    // `add-session-locale` D7: what sessions start with, and why.
    match (&s.session_locale, &s.isolation) {
        (Some(locale), _) => println!("locale: {locale}"),
        (None, Some(_)) => println!(
            "locale: not recorded (brought up before devcroft resolved one; \
             `devcroft up --recreate` resolves it)"
        ),
        (None, None) => {}
    }
    // `add-own-userland`: the generation the keeper started with, beside
    // the installed binary's. A live keeper keeps its own until
    // `up --recreate`, so a difference is worth one line saying so.
    let installed = devcroft::runtime::GENERATION;
    match s.runtime_generation {
        Some(g) if g == installed => println!("runtime: generation {g}"),
        Some(g) => println!(
            "runtime: generation {g} (the installed devcroft embeds {installed}; \
             sessions keep {g} until `devcroft up --recreate`)"
        ),
        None => println!(
            "runtime: not recorded (the installed devcroft embeds generation {installed}; \
             `devcroft up --recreate` starts the sandbox with it)"
        ),
    }
    if s.runtime_shell {
        println!(
            "shell: {}",
            devcroft::runtime::layer::runtime_shell_notice()
        );
    }
    // `add-runtime-provenance`: counts per kind, and every host entry by
    // name, since those are what break reproducibility at this level.
    match &s.base_runtime {
        Some(record) => {
            let counts = record
                .counts()
                .iter()
                .map(|(k, n)| format!("{k} {n}"))
                .collect::<Vec<_>>()
                .join(", ");
            println!("base runtime: {counts} (`policy --render` lists each)");
            for e in record.host_entries() {
                let what = if e.lookup == devcroft::runtime::provenance::BY_NAME {
                    format!("{} (by name)", e.name)
                } else {
                    e.lookup.clone()
                };
                println!(
                    "  host: {what} → {}",
                    e.provenance.path().unwrap_or_default()
                );
            }
        }
        None => println!("base runtime: not recorded (run `devcroft up` to record it)"),
    }
    // A healthy keeper with a dead database must not read as simply
    // healthy (the `services` spec's "failure is visible, never silent"),
    // so failures are named per service rather than summarized.
    match &s.services {
        None => {}
        Some(report) => {
            for svc in &report.states {
                // The pid is only shown while running: process-compose
                // keeps reporting the last pid after a service dies, and
                // printing it next to "failed" reads as though something
                // is still there to inspect.
                // Readiness as fleet's `ls` shows it, only for a service
                // with a probe (`add-service-readiness`): without this an
                // `up` sandbox reported a postgres whose `pg_isready` had
                // not passed exactly as one that had.
                let readiness = match svc.ready {
                    Some(true) => ", ready",
                    Some(false) => ", not ready",
                    None => "",
                };
                match svc.pid {
                    Some(pid) if svc.health == devcroft::services::ServiceHealth::Running => {
                        println!(
                            "service {}: {} pid={pid}{readiness}",
                            svc.name,
                            svc.health.label()
                        )
                    }
                    _ => println!("service {}: {}{readiness}", svc.name, svc.health.label()),
                }
            }
            // A supervisor that never came up, or died, is the failure
            // that used to be invisible: every service disappeared from
            // the listing at once and the sandbox read as healthy.
            if let Some(err) = &report.supervisor_error {
                println!("services: {err} — see `devcroft logs` for output");
            }
            let failed = report
                .states
                .iter()
                .filter(|s| s.health.is_failure())
                .count();
            if failed > 0 {
                println!("services: {failed} failed — see `devcroft logs` for output");
            }
        }
    }

    // `add-port-allocation`: every allocated port with the variable that
    // carries it, since nothing can connect to a value it cannot read. A
    // stopped sandbox keeps its record, but a bare port there would read as
    // though something were listening on it.
    let running = matches!(s.keeper, devcroft::lifecycle::KeeperStatus::Healthy { .. });
    for a in &s.allocations {
        if running {
            println!("port {}={} (service {})", a.var, a.port, a.service);
        } else {
            println!(
                "port {}={} (service {}): recorded for this sandbox; nothing is \
                 listening while it is down",
                a.var, a.port, a.service
            );
        }
    }

    if s.degraded.is_empty() {
        println!("policy: no degraded capabilities on this host");
    } else {
        for d in &s.degraded {
            println!("policy: {d}");
        }
    }
}

/// Prints a sandbox's log, with terminal controls escaped when stdout is a
/// terminal: log content comes from inside the sandbox.
fn print_log_bytes(bytes: Vec<u8>) -> i32 {
    use std::io::Write;
    // SAFETY: `isatty` has no preconditions beyond passing a valid fd integer.
    let rendered = if unsafe { libc::isatty(libc::STDOUT_FILENO) } != 0 {
        devcroft::lifecycle::escape_terminal_controls(&bytes)
    } else {
        bytes
    };
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(&rendered).and_then(|()| out.flush()) {
        eprintln!("devcroft logs: {e}");
        return 1;
    }
    0
}

/// `devcroft logs [name] [--tail N]` (lifecycle spec's "Status and logs"
/// requirement): the keeper log tail, including session spawn/exit
/// records with timestamps (`keeper::connection` writes these to its own
/// stdout/stderr, which `up` redirects to this file).
fn cli_logs(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft logs: usage: devcroft logs [name] [--tail N] [--service <service>] [--follow | -f]";
    let mut name_arg: Option<String> = None;
    let mut tail: Option<usize> = None;
    let mut service: Option<String> = None;
    let mut follow = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--follow" || a == "-f" {
            follow = true;
        } else if a == "--tail" {
            match it.next().and_then(|n| n.parse().ok()) {
                Some(n) => tail = Some(n),
                None => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            }
        } else if let Some(val) = a.strip_prefix("--tail=") {
            match val.parse() {
                Ok(n) => tail = Some(n),
                Err(_) => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            }
        } else if a == "--service" {
            match it.next() {
                Some(s) if !s.is_empty() && service.is_none() => service = Some(s.clone()),
                _ => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            }
        } else if let Some(val) = a.strip_prefix("--service=") {
            if val.is_empty() || service.is_some() {
                eprintln!("{USAGE}");
                return 2;
            }
            service = Some(val.to_string());
        } else if a.starts_with('-') {
            eprintln!("{USAGE}");
            return 2;
        } else if name_arg.is_none() {
            name_arg = Some(a.clone());
        } else {
            eprintln!("{USAGE}");
            return 2;
        }
    }

    let name = match name_arg {
        Some(n) => n,
        None => {
            let cwd = match std::env::current_dir() {
                Ok(dir) => dir,
                Err(e) => {
                    eprintln!("devcroft logs: cannot determine current directory: {e}");
                    return 1;
                }
            };
            match resolve_sandbox_name(&cwd) {
                Ok(n) => n,
                Err(msg) => {
                    eprintln!("devcroft logs: {msg}");
                    return 2;
                }
            }
        }
    };

    if let Ok(Some(_)) = devcroft::vm::load_vm_instance(&name) {
        return match devcroft::vm::logs_vm_instance(&name, tail) {
            Ok(text) => print_log_bytes(text.into_bytes()),
            Err(e) => {
                eprintln!("devcroft logs: {e}");
                e.exit_code()
            }
        };
    }

    match devcroft::lifecycle::logs_bytes(&name, tail) {
        Ok(bytes) => print_log_bytes(bytes),
        Err(e) => {
            eprintln!("devcroft logs: state: {e}");
            1
        }
    }

    use std::io::Write;
    let rendered = if is_tty {
        devcroft::lifecycle::escape_terminal_controls(&snapshot.bytes)
    } else {
        snapshot.bytes
    };
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(&rendered).and_then(|()| out.flush()) {
        eprintln!("devcroft logs: {e}");
        return 1;
    }
    0
}

/// `devcroft ps` (cli spec's "ps lists all sandboxes" scenario): every
/// sandbox with existing state, name/keeper-health/session-count/project-
/// root, no name resolution needed since it lists everything.
/// `devcroft fleet up | ls | stop` (`add-linux-agent-fleet`). Thin over
/// `fleet::commands`, which the tests drive directly.
fn cli_fleet(args: &[String]) -> i32 {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        eprintln!(
            "devcroft fleet: backend: fleet is Linux-only (user namespaces and cgroup v2); \
             on macOS, run devcroft inside a Linux VM"
        );
        4
    }
    #[cfg(target_os = "linux")]
    cli_fleet_linux(args)
}

#[cfg(target_os = "linux")]
fn cli_fleet_linux(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft fleet: usage: devcroft fleet up --agents N \
                         [--cgroup-root P] [--host-root] [--timeout 30m] [--fleet-memory 16G] [--fleet-pids N] [--fleet-cpus 4] [-- <command>] | run <id> -- <command> | ls | inspect <id> \
                         | stop <id> | rm <id>|--all [--yes]";
    let fail = |e: devcroft::fleet::commands::FleetError| {
        eprintln!("devcroft fleet: {e}");
        e.exit_code()
    };

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft fleet: cannot determine current directory: {e}");
            return 1;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("devcroft fleet: cannot locate the devcroft binary: {e}");
            return 1;
        }
    };

    // Only `fleet up` builds a new generation and needs the full manifest
    // (including refusing `[filesystem]` and checking D3 baseline overlaps).
    // Management and teardown commands read only `[sandbox].name` so existing
    // fleets remain stoppable/removable while `[filesystem]` sits in `devcroft.toml`.
    let with_fleet = |run: &dyn Fn(
        &devcroft::fleet::commands::FleetRef,
        &std::path::Path,
    ) -> i32|
     -> i32 {
        let (sandbox_name, project_root) = match devcroft::config::load_sandbox_name(&cwd) {
            Ok(v) => v,
            Err(devcroft::config::ConfigError::NotFound) => {
                eprintln!(
                    "devcroft fleet: config: no devcroft.toml found in this directory or its ancestors; pass a sandbox name explicitly.{}",
                    known_sandboxes_suffix()
                );
                return 2;
            }
            Err(e) => {
                eprintln!("devcroft fleet: config: {e}");
                return 2;
            }
        };
        let state_dir = match devcroft::lifecycle::fleet_state_dir(&sandbox_name) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("devcroft fleet: config: {e}");
                return 2;
            }
        };
        let fleet = devcroft::fleet::commands::FleetRef {
            state_dir: &state_dir,
            sandbox_name: &sandbox_name,
            project_root: &project_root,
            exe: &exe,
        };
        run(&fleet, &state_dir)
    };

    match args.first().map(String::as_str) {
        Some("up") => {
            let (manifest, project_root) = match discover_manifest(&cwd) {
                Ok(v) => v,
                Err(msg) => {
                    eprintln!("devcroft fleet: config: {msg}");
                    return 2;
                }
            };
            if let Err(e) =
                devcroft::policy::check_project_root_against_baseline_denials(&project_root)
            {
                eprintln!("devcroft fleet: config: {e}");
                return 2;
            }
            let state_dir = match devcroft::lifecycle::fleet_state_dir(&manifest.sandbox.name) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("devcroft fleet: config: {e}");
                    return 2;
                }
            };
            let mut agents = None;
            let mut cgroup_root =
                std::env::var_os("DEVCROFT_FLEET_CGROUP_ROOT").map(std::path::PathBuf::from);
            let mut view = true;
            let mut limits = devcroft::fleet::cgroup::Limits::default();
            let mut fleet_limits = devcroft::fleet::cgroup::FleetLimits::default();
            let mut timeout = None;
            let mut task = None;
            let mut rest = args[1..].iter();
            while let Some(a) = rest.next() {
                // Everything after `--` is the command each agent runs as
                // its first task.
                if a == "--" {
                    let command: Vec<String> = rest.by_ref().cloned().collect();
                    if command.is_empty() {
                        eprintln!("devcroft fleet: config: `--` needs a command after it");
                        return 2;
                    }
                    task = Some(command);
                    break;
                }
                let parsed = match a.as_str() {
                    "--agents" => {
                        agents = rest.next().and_then(|n| n.parse::<usize>().ok());
                        Ok(())
                    }
                    "--cgroup-root" => {
                        cgroup_root = rest.next().map(std::path::PathBuf::from);
                        Ok(())
                    }
                    "--host-root" => {
                        view = false;
                        Ok(())
                    }
                    "--memory" => fleet_size(rest.next(), a).map(|v| limits.memory_max = Some(v)),
                    "--pids" => fleet_count(rest.next(), a).map(|v| limits.pids_max = Some(v)),
                    "--cpu-weight" => {
                        fleet_weight(rest.next(), a).map(|v| limits.cpu_weight = Some(v))
                    }
                    "--io-weight" => {
                        fleet_weight(rest.next(), a).map(|v| limits.io_weight = Some(v))
                    }
                    "--fleet-memory" => {
                        fleet_size(rest.next(), a).map(|v| fleet_limits.memory_max = Some(v))
                    }
                    "--fleet-pids" => {
                        fleet_count(rest.next(), a).map(|v| fleet_limits.pids_max = Some(v))
                    }
                    "--fleet-cpus" => {
                        fleet_cpus(rest.next(), a).map(|v| fleet_limits.cpu_millis = Some(v))
                    }
                    "--timeout" => fleet_duration(rest.next(), a).map(|v| timeout = Some(v)),
                    _ => Err(String::new()),
                };
                if let Err(msg) = parsed {
                    if msg.is_empty() {
                        eprintln!("{USAGE}");
                    } else {
                        eprintln!("devcroft fleet: config: {msg}");
                    }
                    return 2;
                }
            }
            let Some(agents) = agents else {
                eprintln!("{USAGE}");
                return 2;
            };
            let Some(cgroup_root) = cgroup_root else {
                eprintln!(
                    "devcroft fleet: backend: no delegated cgroup v2 subtree given; pass \
                     --cgroup-root or set DEVCROFT_FLEET_CGROUP_ROOT (finding systemd's \
                     delegated subtree automatically is not built yet)"
                );
                return 4;
            };
            let provider = match devcroft::provider::ProviderKind::from_name(&manifest.env.provider)
            {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("devcroft fleet: provider: {e}");
                    return 3;
                }
            };
            let authorized = match fleet_client_key() {
                Ok(k) => k,
                Err(msg) => {
                    eprintln!("devcroft fleet: ssh: {msg}");
                    return 5;
                }
            };
            let req = devcroft::fleet::commands::UpRequest {
                manifest: &manifest,
                project_root: &project_root,
                cgroup_root: &cgroup_root,
                agents,
                view,
                exe: &exe,
                authorized_key_pem: &authorized,
                state_dir: &state_dir,
                limits,
                fleet_limits,
                timeout,
                task,
            };
            match devcroft::fleet::commands::up(&provider, &req) {
                Ok(started) => {
                    // Every fleet limit as applied; the host-derived ones
                    // said to be, so a default is never silent.
                    let l = &started.fleet_limits;
                    let shown = |name: &str, value: Option<String>| {
                        let value = value.unwrap_or_else(|| "unlimited".into());
                        if started.defaulted.contains(&name) {
                            format!("{name} {value} (default)")
                        } else {
                            format!("{name} {value}")
                        }
                    };
                    eprintln!(
                        "devcroft fleet: fleet limits: {}, {}, {}",
                        shown("memory", l.memory_max.map(nono::resource::format_bytes)),
                        shown(
                            "cpus",
                            l.cpu_millis.map(|m| format!("{}", m as f64 / 1000.0))
                        ),
                        shown("pids", l.pids_max.map(|n| n.to_string())),
                    );
                    for d in &started.degraded {
                        eprintln!(
                            "devcroft fleet: warning: {d} (fallback: the other limits apply)"
                        );
                    }
                    let mut failed = false;
                    for a in &started.started {
                        println!("{}\t{}", a.id, a.workspace.display());
                        if let Some(t) = &a.task {
                            println!("  task {t} started");
                        }
                        // Not up: a hook failed, or it never answered. The
                        // exit status says so, as `up` does for a sandbox.
                        if let Some(why) = &a.failed {
                            failed = true;
                            eprintln!("  {}: did not start: {why}", a.id);
                            continue;
                        }
                        use devcroft::fleet::commands::ServicesOutcome;
                        let states = |v: &[(String, String)]| {
                            v.iter()
                                .map(|(n, s)| format!("{n}: {s}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        match &a.services {
                            ServicesOutcome::None => {}
                            ServicesOutcome::Ready => println!("  services ready"),
                            ServicesOutcome::Failed(v) => {
                                failed = true;
                                eprintln!("  {}: services failed: {}", a.id, states(v));
                            }
                            ServicesOutcome::NotReady(v) => {
                                failed = true;
                                eprintln!("  {}: services not ready in time: {}", a.id, states(v));
                            }
                        }
                    }
                    println!(
                        "each agent works on a clone of HEAD; uncommitted changes are not in it"
                    );
                    // The agents stay up either way; the exit status says
                    // whether they are all ready for work.
                    if failed { 1 } else { 0 }
                }
                Err(e) => fail(e),
            }
        }
        Some("ls") if args.len() == 1 => {
            with_fleet(&|fleet, _| match devcroft::fleet::commands::ls(fleet) {
                Ok(agents) if agents.is_empty() => {
                    println!("no agents");
                    0
                }
                Ok(agents) => {
                    for a in agents {
                        let state = match a.record.state {
                            devcroft::fleet::supervisor::AgentState::Running => "running",
                            devcroft::fleet::supervisor::AgentState::Stopped => "stopped",
                        };
                        let mem = a
                            .memory_bytes
                            .map(|b| format!("{} MiB", b / (1 << 20)))
                            .unwrap_or_else(|| "-".into());
                        let cpu = a
                            .cpu_usec
                            .map(|u| format!("{:.1}s cpu", u as f64 / 1e6))
                            .unwrap_or_else(|| "-".into());
                        let ports = if a.record.port_mappings.is_empty() {
                            "-".to_string()
                        } else {
                            a.record
                                .port_mappings
                                .iter()
                                .map(|p| format!("{}:{}->{}", p.service, p.host, p.agent))
                                .collect::<Vec<_>>()
                                .join(",")
                        };
                        let now = devcroft::fleet::report::now_unix();
                        let task = match &a.task {
                            None => "-".to_string(),
                            Some(t) if t.outcome == devcroft::fleet::task::Outcome::Running => {
                                let output = a
                                    .last_output_unix
                                    .map(|at| format!(", output {} ago", ago(now, at)))
                                    .unwrap_or_else(|| ", no output yet".into());
                                format!("{} running {}{output}", t.id, ago(now, t.started_unix))
                            }
                            Some(t) => format!("{} {}", t.id, t.outcome.short()),
                        };
                        // Reported by the agent, beside what devcroft observed.
                        let attention = match &a.report {
                            Ok(Some(r)) if r.attention.is_some() => "attention",
                            Err(_) => "report unreadable",
                            _ => "-",
                        };
                        println!(
                            "{}\t{state}\t{mem}\t{cpu}\t{ports}\t{task}\t{attention}\t{}",
                            a.record.id,
                            a.record.workspace.display()
                        );
                    }
                    0
                }
                Err(e) => fail(e),
            })
        }
        Some("inspect") if args.len() == 2 => with_fleet(&|fleet, state_dir| {
            match devcroft::fleet::commands::inspect(fleet, &args[1]) {
                Ok(a) => {
                    let r = &a.record;
                    println!("id\t{}", r.id);
                    println!("state\t{:?}", r.state);
                    // Where the agent sees it, then where it is on the host,
                    // when the two differ (a view puts it at /workspace).
                    match &r.inside {
                        Some(inside) if *inside != r.workspace => println!(
                            "workspace\t{} (host: {})",
                            inside.display(),
                            r.workspace.display()
                        ),
                        _ => println!("workspace\t{}", r.workspace.display()),
                    }
                    println!("cgroup\t{}", r.cgroup.display());
                    // The integration step: the host fetches the agent's work
                    // from its clone (agents cannot push, `settle_clone`).
                    if let Some(clone) =
                        devcroft::fleet::commands::agent_clone_root(&r.workspace, &r.id)
                    {
                        println!(
                            "fetch\tgit fetch {} HEAD:refs/agents/{}",
                            clone.display(),
                            r.id
                        );
                    }
                    println!(
                        "view\t{}",
                        if r.view { "minimal root" } else { "host root" }
                    );
                    println!("policy\t{}", r.policy_fingerprint);
                    if let Some(b) = a.memory_bytes {
                        println!("memory\t{b} bytes");
                    }
                    if let Some(u) = a.cpu_usec {
                        println!("cpu\t{:.3}s", u as f64 / 1e6);
                    }
                    let l = &r.limits;
                    let limit = |v: Option<String>| v.unwrap_or_else(|| "unlimited".into());
                    println!(
                        "limits\tmemory {}, pids {}, cpu weight {}, io weight {}",
                        limit(l.memory_max.map(nono::resource::format_bytes)),
                        limit(l.pids_max.map(|n| n.to_string())),
                        l.cpu_weight
                            .map(|w| w.to_string())
                            .unwrap_or_else(|| "default".into()),
                        l.io_weight
                            .map(|w| w.to_string())
                            .unwrap_or_else(|| "default".into()),
                    );
                    // `service-ports` 5.4: established, none declared, and
                    // released are three different answers.
                    if r.exposes.is_empty() {
                        println!("mappings\tnone declared");
                    } else if r.port_mappings.is_empty() {
                        println!("mappings\treleased ({} declared)", r.exposes.join(", "));
                    }
                    for p in &r.port_mappings {
                        println!(
                            "mapping\t{}: 127.0.0.1:{} -> {} in the agent",
                            p.service, p.host, p.agent
                        );
                    }
                    // Queried live, only while running: a stopped agent's
                    // supervisor is gone with it.
                    if r.state == devcroft::fleet::supervisor::AgentState::Running
                        && !r.services.is_empty()
                    {
                        let socket = devcroft::services::socket_path(&r.workspace, &r.id);
                        let report = devcroft::services::reconcile(
                            &r.services,
                            devcroft::services::query(&socket),
                        );
                        for s in &report.states {
                            let readiness = match s.ready {
                                Some(true) => ", ready",
                                Some(false) => ", not ready",
                                None => "",
                            };
                            println!("service\t{}: {}{readiness}", s.name, s.health.label());
                        }
                        if let Some(e) = &report.supervisor_error {
                            println!("services\t{e}");
                        }
                    }
                    if let Some(t) = r.timeout_secs {
                        println!("timeout\t{t}s from start");
                    }
                    // Only PID 1's own report says how it ended; a `stop`
                    // or a whole-leaf kill leaves none.
                    match r.exit {
                        Some(e) if e.timed_out => {
                            println!("ended\ttimed out (exit {})", e.code)
                        }
                        Some(e) => println!("ended\texit {}", e.code),
                        None => {}
                    }
                    if let Some(e) = r.evidence {
                        println!(
                            "died\t{} OOM kill(s), {} whole-agent OOM kill(s), {} fork(s) refused",
                            e.oom_kills, e.oom_group_kills, e.forks_denied
                        );
                    }
                    if let Some(p) = &a.pressure {
                        println!(
                            "pressure\t{} fork(s) refused, {} OOM kill(s) so far; sessions may \
                             not start, `fleet stop` still works",
                            p.forks_denied, p.oom_kills
                        );
                    }
                    print_task_and_report(&a, state_dir);
                    0
                }
                Err(e) => fail(e),
            }
        }),
        Some("rm") => {
            let yes = args.iter().any(|a| a == "--yes");
            let targets: Vec<&String> = args[1..].iter().filter(|a| *a != "--yes").collect();
            let [target] = targets[..] else {
                eprintln!("{USAGE}");
                return 2;
            };
            if !yes && !stdout_is_tty() {
                eprintln!(
                    "devcroft fleet: removing agents deletes their clones; pass --yes to run \
                     non-interactively"
                );
                return 2;
            }
            with_fleet(&|fleet, _| {
                if *target == "--all" {
                    match devcroft::fleet::commands::rm_all(fleet) {
                        Ok(ids) => {
                            println!("removed {} agent(s) and the fleet", ids.len());
                            0
                        }
                        Err(e) => fail(e),
                    }
                } else {
                    match devcroft::fleet::commands::rm(fleet, target) {
                        Ok(()) => {
                            println!("removed {target} and its clone");
                            0
                        }
                        Err(e) => fail(e),
                    }
                }
            })
        }
        Some("run") if args.len() >= 3 => {
            let id = &args[1];
            let command: Vec<String> = match args[2].as_str() {
                "--" => args[3..].to_vec(),
                _ => args[2..].to_vec(),
            };
            if command.is_empty() {
                eprintln!("{USAGE}");
                return 2;
            }
            with_fleet(
                &|fleet, _| match devcroft::fleet::commands::run(fleet, id, &command) {
                    Ok(task) => {
                        println!("{id}\t{}", task.id);
                        0
                    }
                    Err(e) => fail(e),
                },
            )
        }
        Some("stop") if args.len() == 2 => {
            with_fleet(
                &|fleet, _| match devcroft::fleet::commands::stop(fleet, &args[1]) {
                    Ok(()) => {
                        println!("stopped {}", args[1]);
                        0
                    }
                    Err(e) => fail(e),
                },
            )
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

/// `--timeout 30m`: a whole number with a unit, `s`, `m` or `h`. The unit
/// is required: a bare number's unit is a guess.
#[cfg(target_os = "linux")]
fn fleet_duration(value: Option<&String>, flag: &str) -> Result<std::time::Duration, String> {
    let v = value.ok_or_else(|| format!("{flag} needs a value"))?;
    let bad = || format!("{flag} {v}: expected a whole number with s, m or h, such as 90s or 2h");
    let (n, unit) = v.split_at(v.len().saturating_sub(1));
    let n: u64 = n.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => n,
        "m" => n.checked_mul(60).ok_or_else(bad)?,
        "h" => n.checked_mul(3600).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    if secs == 0 {
        return Err(format!("{flag} must be more than zero"));
    }
    Ok(std::time::Duration::from_secs(secs))
}

/// `--memory 4G`: a size, in nono's syntax (`K`/`M`/`G` suffixes).
#[cfg(target_os = "linux")]
fn fleet_size(value: Option<&String>, flag: &str) -> Result<u64, String> {
    let v = value.ok_or_else(|| format!("{flag} needs a size, such as 4G"))?;
    nono::resource::parse_size(v).map_err(|e| format!("{flag} {v}: {e}"))
}

/// `--fleet-cpus 2.5`: CPUs, in thousandths at most, more than zero.
#[cfg(target_os = "linux")]
fn fleet_cpus(value: Option<&String>, flag: &str) -> Result<u64, String> {
    let v = value.ok_or_else(|| format!("{flag} needs a number of CPUs, such as 2 or 0.5"))?;
    let bad = || format!("{flag} {v}: expected a positive number of CPUs, such as 2 or 0.5");
    let (whole, frac) = v.split_once('.').unwrap_or((v, ""));
    if whole.is_empty() && frac.is_empty()
        || frac.len() > 3
        || !whole
            .chars()
            .chain(frac.chars())
            .all(|c| c.is_ascii_digit())
    {
        return Err(bad());
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| bad())?
    };
    let frac: u64 = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    match whole.checked_mul(1000).and_then(|w| w.checked_add(frac)) {
        Some(m) if m > 0 => Ok(m),
        _ => Err(bad()),
    }
}

/// `--pids 512`: a positive count.
#[cfg(target_os = "linux")]
fn fleet_count(value: Option<&String>, flag: &str) -> Result<u64, String> {
    let v = value.ok_or_else(|| format!("{flag} needs a number"))?;
    match v.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("{flag} {v}: expected a positive number")),
    }
}

/// `--cpu-weight 200`: cgroup v2's weight range, 1-10000 (100 is the
/// default), checked here rather than left to an EINVAL at leaf creation.
#[cfg(target_os = "linux")]
fn fleet_weight(value: Option<&String>, flag: &str) -> Result<u32, String> {
    let v = value.ok_or_else(|| format!("{flag} needs a weight, 1-10000"))?;
    match v.parse::<u32>() {
        Ok(n) if (1..=10000).contains(&n) => Ok(n),
        _ => Err(format!(
            "{flag} {v}: expected a weight from 1 to 10000 (100 is the default)"
        )),
    }
}

/// The client public key every agent's SSH server accepts: the same
/// devcroft identity `up` uses for every sandbox.
#[cfg(target_os = "linux")]
fn fleet_client_key() -> Result<String, String> {
    let (private, public) = devcroft::lifecycle::client_key_paths().map_err(|e| e.to_string())?;
    let key = devcroft::ssh::ensure_client_keypair(&private, &public).map_err(|e| e.to_string())?;
    key.public_key().to_openssh().map_err(|e| e.to_string())
}

fn cli_ps() -> i32 {
    let vm_instances = match devcroft::vm::list_vm_instances() {
        Ok(list) => list,
        Err(e) => {
            eprintln!("devcroft ps: {e}");
            return e.exit_code();
        }
    };
    let vm_by_name: std::collections::BTreeMap<String, devcroft::vm::VmCliInstance> = vm_instances
        .into_iter()
        .map(|inst| (inst.meta.sandbox_name.clone(), inst))
        .collect();

    match devcroft::lifecycle::ps() {
        Ok(sandboxes) => {
            let mut printed_any = false;
            for s in sandboxes {
                if let Some(vm) = vm_by_name.get(&s.name)
                    && s.project_root.is_none()
                {
                    let health = if let Ok(st) = devcroft::vm::status_vm_instance(&s.name) {
                        match (
                            st.health.helper,
                            st.health.keeper,
                            st.uptime_secs,
                            st.session_count,
                        ) {
                            (
                                devcroft::vm::ComponentHealth::Healthy,
                                devcroft::vm::ComponentHealth::Healthy,
                                Some(uptime),
                                Some(sessions),
                            ) => format!(
                                "vm healthy (gen {}, uptime {uptime}s, {sessions} session(s))",
                                st.instance.state.instance_generation
                            ),
                            (devcroft::vm::ComponentHealth::Healthy, _, _, _) => format!(
                                "vm degraded (gen {})",
                                st.instance.state.instance_generation
                            ),
                            _ => format!(
                                "vm stopped (gen {})",
                                st.instance.state.instance_generation
                            ),
                        }
                    } else {
                        "vm stopped".to_string()
                    };
                    println!(
                        "{}\t[vm]\t{}\t{}",
                        vm.meta.sandbox_name,
                        health,
                        vm.meta.project_root.display()
                    );
                    printed_any = true;
                    continue;
                }

                let health = match s.keeper {
                    devcroft::lifecycle::KeeperStatus::None => "not running".to_string(),
                    devcroft::lifecycle::KeeperStatus::Stale => "stale".to_string(),
                    devcroft::lifecycle::KeeperStatus::Healthy {
                        uptime_secs,
                        session_count,
                    } => format!("healthy (uptime {uptime_secs}s, {session_count} session(s))"),
                };
                // A column of its own, so one `ps` answers which sandbox is
                // waiting on a human; the message is `status`'s to show.
                let attention = match &s.attention {
                    Ok(Some(_)) => "attention",
                    Ok(None) => "-",
                    Err(_) => "attention?",
                };
                println!(
                    "{}\t{}\t{}\t{}",
                    s.name,
                    health,
                    s.project_root.as_deref().unwrap_or("-"),
                    attention
                );
                printed_any = true;
                // Services listed individually, indented under their
                // sandbox, and labelled — the `cli` spec requires services
                // and sessions be distinguishable, and the single
                // "process-compose (services)" registry entry that makes
                // teardown work is deliberately not the reporting unit.
                if let Some(root) = s.project_root.as_deref() {
                    let socket =
                        devcroft::services::socket_path(std::path::Path::new(root), &s.name);
                    // Reconciled, same as `status`: a declared service
                    // the supervisor never accepted must be listed, not
                    // omitted.
                    let report = devcroft::services::reconcile(
                        &s.declared_services,
                        devcroft::services::supervisor().query(&socket),
                    );
                    for svc in &report.states {
                        println!("  service:{}\t{}", svc.name, svc.health.label());
                    }
                    if let Some(err) = &report.supervisor_error {
                        println!("  services\t{err}");
                    }
                }
            }
            if !printed_any {
                println!("no sandboxes");
            }
            0
        }
        Err(e) => {
            eprintln!("devcroft ps: state: {e}");
            1
        }
    }
}

fn parse_local_forward_spec(raw: &str) -> Result<devcroft::vm::LocalPortForward, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    match parts.as_slice() {
        [local, guest] => {
            let local_port = local
                .parse::<u16>()
                .map_err(|_| format!("invalid local port in `-L {raw}`"))?;
            let guest_port = guest
                .parse::<u16>()
                .map_err(|_| format!("invalid guest port in `-L {raw}`"))?;
            Ok(devcroft::vm::LocalPortForward {
                local_port,
                guest_port,
            })
        }
        ["127.0.0.1", local, "127.0.0.1", guest] => {
            let local_port = local
                .parse::<u16>()
                .map_err(|_| format!("invalid local port in `-L {raw}`"))?;
            let guest_port = guest
                .parse::<u16>()
                .map_err(|_| format!("invalid guest port in `-L {raw}`"))?;
            Ok(devcroft::vm::LocalPortForward {
                local_port,
                guest_port,
            })
        }
        _ => Err(format!(
            "`-L {raw}` must be `127.0.0.1:<local>:127.0.0.1:<guest>` or `<local>:<guest>`"
        )),
    }
}

/// `devcroft ssh [--no-up] [name] [-N] [-L <local>:<guest>]`: connects over
/// the sandbox's own SSH server (`CommandExt::exec` into `ssh`), routing VM
/// instances through hardened `UserKnownHostsFile` and loopback-only forwards.
fn cli_ssh(args: &[String]) -> i32 {
    use std::os::unix::process::CommandExt;

    const USAGE: &str = "devcroft ssh: usage: devcroft ssh [--no-up] [name] [-N] [-L 127.0.0.1:<local>:127.0.0.1:<guest>] [-- <cmd>...]";
    let mut no_up = false;
    let mut tunnel_only = false;
    let mut forwards: Vec<devcroft::vm::LocalPortForward> = Vec::new();
    let mut name_args: Vec<String> = Vec::new();
    let mut remote_cmd: Vec<String> = Vec::new();

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => {
                remote_cmd.extend(it.cloned());
                break;
            }
            "--no-up" => no_up = true,
            "-N" => tunnel_only = true,
            "-L" => {
                let Some(spec) = it.next() else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                match parse_local_forward_spec(spec) {
                    Ok(fwd) => forwards.push(fwd),
                    Err(msg) => {
                        eprintln!("devcroft ssh: {msg}");
                        return 2;
                    }
                }
            }
            _ if a.starts_with('-') => {
                eprintln!("{USAGE}");
                return 2;
            }
            _ => name_args.push(a.clone()),
        }
    }
    if name_args.len() > 1 {
        eprintln!("{USAGE}");
        return 2;
    }
    if tunnel_only && !remote_cmd.is_empty() {
        eprintln!("devcroft ssh: `-N` cannot be combined with a remote command");
        return 2;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft ssh: cannot determine current directory: {e}");
            return 1;
        }
    };
    let sandbox_name = match name_args.first() {
        Some(name) => name.clone(),
        None => match resolve_sandbox_name(&cwd) {
            Ok(name) => name,
            Err(msg) => {
                eprintln!("devcroft ssh: {msg}");
                return 2;
            }
        },
    };

    let devcroft_bin = std::env::current_exe().unwrap_or_else(|_| "devcroft".into());
    match devcroft::vm::load_vm_instance(&sandbox_name) {
        Ok(Some(vm)) => {
            if !vm
                .state
                .host_process
                .as_ref()
                .is_some_and(devcroft::vm::is_owned_helper_alive)
            {
                eprintln!(
                    "devcroft ssh: VM sandbox '{sandbox_name}' is not running; run `devcroft up --vm` first"
                );
                return 5;
            }
            if let Err(code) = check_vm_attach(&vm, "ssh") {
                return code;
            }
            let host_alias = format!("{sandbox_name}.devcroft");
            let proxy_cmd = format!("{} proxy --no-up %n", devcroft_bin.display());
            let mut ssh_args = match if tunnel_only && forwards.len() == 1 {
                devcroft::vm::guest_served_editor_forward_args(
                    &host_alias,
                    &proxy_cmd,
                    &vm.meta.ssh_identity_file,
                    &vm.meta.ssh_known_hosts,
                    forwards[0].local_port,
                    forwards[0].guest_port,
                )
            } else {
                devcroft::vm::build_vm_ssh_client_args(
                    &host_alias,
                    &proxy_cmd,
                    &vm.meta.ssh_identity_file,
                    &vm.meta.ssh_known_hosts,
                    &forwards,
                )
            } {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("devcroft ssh: {e}");
                    return i32::from(e.layer().exit_code());
                }
            };
            if tunnel_only && forwards.len() != 1 {
                let tail = ssh_args.pop().expect("host alias present");
                ssh_args.push("-N".to_string());
                ssh_args.push(tail);
            }
            if !remote_cmd.is_empty() {
                ssh_args.push("--".to_string());
                ssh_args.extend(remote_cmd);
            }
            let err = std::process::Command::new("ssh").args(&ssh_args).exec();
            eprintln!("devcroft ssh: exec ssh: {err}");
            return 1;
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("devcroft ssh: {e}");
            return e.exit_code();
        }
    }

    if tunnel_only || !forwards.is_empty() {
        eprintln!(
            "devcroft ssh: `-N` and `-L` guest-served forwards are supported for VM instances; omit them for native SSH"
        );
        return 2;
    }

    if let Err(e) = ensure_client_keypair() {
        eprintln!("devcroft ssh: {e}");
        return 3;
    }
    if !no_up && let Err((msg, code)) = maybe_auto_up(&sandbox_name, &cwd) {
        eprintln!("devcroft ssh: {msg}");
        return code;
    }
    if let Err((msg, code)) = check_attach_if_healthy(&sandbox_name, &cwd) {
        eprintln!("devcroft ssh: {msg}");
        return code;
    }
    let (identity, _) = match devcroft::lifecycle::client_key_paths() {
        Ok(paths) => paths,
        Err(e) => {
            eprintln!("devcroft ssh: resolving client key path: {e}");
            return 1;
        }
    };

    // `--no-up` on the inner `proxy`: this command already brought the
    // sandbox up (or confirmed it didn't need to be), so `proxy` doesn't
    // need to repeat that check.
    let err = std::process::Command::new("ssh")
        .arg("-o")
        .arg("StrictHostKeyChecking=no")
        .arg("-o")
        .arg("UserKnownHostsFile=/dev/null")
        .arg("-o")
        .arg("IdentitiesOnly=yes")
        .arg("-o")
        .arg(format!(
            "ProxyCommand={} proxy --no-up %n",
            devcroft_bin.display()
        ))
        .arg("-i")
        .arg(&identity)
        .arg(format!("{sandbox_name}.devcroft"))
        .exec(); // replaces this process on success; only returns on failure
    eprintln!("devcroft ssh: exec ssh: {err}");
    1
}

fn resolve_runtime_project_arg(
    args: &[String],
    usage: &str,
    cmd: &str,
) -> Result<devcroft::vm::ProjectIdentity, i32> {
    let mut project_flag: Option<std::path::PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--project" {
            let Some(v) = it.next() else {
                eprintln!("{usage}");
                return Err(2);
            };
            project_flag = Some(std::path::PathBuf::from(v));
        } else if let Some(v) = a.strip_prefix("--project=") {
            project_flag = Some(std::path::PathBuf::from(v));
        } else {
            eprintln!("{usage}");
            return Err(2);
        }
    }

    let cwd = std::env::current_dir().map_err(|e| {
        eprintln!("devcroft runtime {cmd}: cannot determine current directory: {e}");
        1
    })?;
    let raw_root = match project_flag {
        Some(p) => {
            if p.is_absolute() {
                p
            } else {
                cwd.join(p)
            }
        }
        None => match devcroft::config::discover(&cwd) {
            Ok(manifest_path) => manifest_path.parent().unwrap_or(&cwd).to_path_buf(),
            Err(_) => cwd,
        },
    };
    devcroft::vm::ProjectIdentity::from_root(&raw_root).map_err(|e| {
        eprintln!("devcroft runtime {cmd}: {e}");
        i32::from(e.layer().exit_code())
    })
}

/// `devcroft runtime grant [--project <path>] [--yes]`: show what this
/// project's `devcroft.toml` requests for VM mode (`network.allow` hosts and
/// `[env] forward` names) and accept it for this revision of the manifest.
/// A changed manifest is asked again.
fn cli_runtime_grant(args: &[String]) -> i32 {
    const SUB_USAGE: &str =
        "devcroft runtime grant: usage: devcroft runtime grant [--project <path>] [--yes]";
    let yes = args.iter().any(|a| a == "--yes");
    let rest: Vec<String> = args.iter().filter(|a| *a != "--yes").cloned().collect();
    let project = match resolve_runtime_project_arg(&rest, SUB_USAGE, "grant") {
        Ok(p) => p,
        Err(code) => return code,
    };
    let manifest_path = project.as_path().join(devcroft::config::MANIFEST_FILE_NAME);
    let text = match std::fs::read_to_string(&manifest_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("devcroft runtime grant: {}: {e}", manifest_path.display());
            return 2;
        }
    };
    let manifest = match devcroft::config::parse(&text) {
        Ok((m, _)) => m,
        Err(e) => {
            eprintln!("devcroft runtime grant: {e}");
            return 2;
        }
    };
    let definition = match devcroft::vm::project_definition_sha256(project.as_path()) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("devcroft runtime grant: {e}");
            return e.exit_code();
        }
    };
    let egress = manifest.network.allow.clone();
    let forward = manifest.env.forward.clone();
    println!(
        "devcroft: {} (devcroft.toml sha256={definition}) requests for VM mode:",
        project.as_path().display()
    );
    if egress.is_empty() && forward.is_empty() {
        println!("  nothing: no network.allow hosts and no [env] forward names");
    }
    for host in &egress {
        println!("  egress: {host}");
    }
    for name in &forward {
        println!("  forward: {name} (its value is copied from your shell into the VM)");
    }
    if !yes {
        if !stdout_is_tty() {
            eprintln!("devcroft runtime grant: pass --yes to accept non-interactively");
            return 2;
        }
        print!("Grant these for this revision of devcroft.toml? [y/N] ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err()
            || !matches!(answer.trim(), "y" | "Y" | "yes")
        {
            println!("devcroft: nothing granted.");
            return 1;
        }
    }
    let Some(path) = devcroft::vm::RuntimeGrantStore::user_grants_path() else {
        eprintln!("devcroft runtime grant: HOME or XDG_CONFIG_HOME must be set");
        return 1;
    };
    let mut store = match devcroft::vm::RuntimeGrantStore::load_from(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("devcroft runtime grant: {e}");
            return i32::from(e.layer().exit_code());
        }
    };
    store.grant_vm_access(
        &project,
        &definition,
        egress,
        forward,
        devcroft::vm::current_grant_timestamp(),
    );
    if let Err(e) = store.save(&path) {
        eprintln!("devcroft runtime grant: {e}");
        return i32::from(e.layer().exit_code());
    }
    println!(
        "devcroft: granted for this revision of devcroft.toml (saved in {})",
        path.display()
    );
    0
}

/// `devcroft runtime status | list | grant | grant-native | grant-trusted-editor | export-disk`
fn cli_runtime(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft runtime: usage: devcroft runtime <status|list|grant|grant-native|grant-trusted-editor|install-local|export-disk> [args...]";
    let Some((sub, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    match sub.as_str() {
        "status" => {
            if !rest.is_empty() {
                eprintln!("devcroft runtime status: takes no arguments");
                return 2;
            }
            let host = devcroft::vm::current_host_platform();
            let qual = devcroft::vm::qualification_for(host);
            println!("host: {}", host.as_str());
            println!("default-runtime: process (VM mode is opt-in via `devcroft up --vm`)");
            match qual.status {
                devcroft::vm::QualificationStatus::QualifiedOptIn {
                    adapter,
                    guest_target,
                    min_os,
                    required_controls,
                } => {
                    println!(
                        "qualification: qualified-opt-in ({} -> {}, {min_os})",
                        adapter.as_str(),
                        guest_target.as_str()
                    );
                    println!("required-controls: {}", required_controls.join(", "));
                }
                devcroft::vm::QualificationStatus::Unqualified {
                    reason,
                    regression_requirement,
                } => {
                    println!("qualification: unqualified ({reason})");
                    println!("regression-requirement: {regression_requirement}");
                }
            }
            println!("accepted-assessment: {}", qual.accepted_assessment);
            println!(
                "rollback-creation-disabled: {}",
                vm_rollback_creation_disabled()
            );
            match devcroft::vm::RuntimeGrantStore::user_grants_path() {
                Some(path) => println!("grants-file: {}", path.display()),
                None => println!("grants-file: unavailable (HOME/XDG_CONFIG_HOME unset)"),
            }
            match devcroft::vm::inspect_default_vm_bundle() {
                Ok(Some(bundle)) => println!(
                    "vm-artifacts: installed ({}{}, {})",
                    bundle.manifest_version,
                    if bundle.has_workload {
                        " +workload"
                    } else {
                        ""
                    },
                    bundle.manifest_path.display()
                ),
                Ok(None) => println!(
                    "vm-artifacts: not installed (run `devcroft runtime install-local ...`)"
                ),
                Err(e) => println!("vm-artifacts: invalid ({e})"),
            }
            0
        }
        "list" => {
            if !rest.is_empty() {
                eprintln!("devcroft runtime list: takes no arguments");
                return 2;
            }
            let store = match devcroft::vm::RuntimeGrantStore::load() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("devcroft runtime list: {e}");
                    return i32::from(e.layer().exit_code());
                }
            };
            if store.grants.is_empty() {
                println!("no runtime grants recorded");
                return 0;
            }
            for g in &store.grants {
                let runtime = match g.runtime {
                    Some(devcroft::vm::GrantedRuntime::Native) => "native",
                    None => "-",
                };
                println!(
                    "{}\truntime={runtime}\ttrusted_editor={}\tgranted_at={}",
                    g.project_root.display(),
                    if g.trusted_editor { "yes" } else { "no" },
                    g.granted_at
                );
            }
            0
        }
        "grant-native" => {
            const SUB_USAGE: &str = "devcroft runtime grant-native: usage: devcroft runtime grant-native [--project <path>]";
            let project = match resolve_runtime_project_arg(rest, SUB_USAGE, "grant-native") {
                Ok(p) => p,
                Err(code) => return code,
            };
            let Some(path) = devcroft::vm::RuntimeGrantStore::user_grants_path() else {
                eprintln!("devcroft runtime grant-native: HOME or XDG_CONFIG_HOME must be set");
                return 1;
            };
            let mut store = match devcroft::vm::RuntimeGrantStore::load_from(&path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("devcroft runtime grant-native: {e}");
                    return i32::from(e.layer().exit_code());
                }
            };
            store.grant_native(&project, devcroft::vm::current_grant_timestamp());
            if let Err(e) = store.save(&path) {
                eprintln!("devcroft runtime grant-native: {e}");
                return i32::from(e.layer().exit_code());
            }
            println!(
                "devcroft: granted native runtime authority to {} (saved in {})",
                project.as_path().display(),
                path.display()
            );
            0
        }
        "grant" => cli_runtime_grant(rest),
        "grant-trusted-editor" => {
            const SUB_USAGE: &str = "devcroft runtime grant-trusted-editor: usage: devcroft runtime grant-trusted-editor [--project <path>]";
            let project = match resolve_runtime_project_arg(rest, SUB_USAGE, "grant-trusted-editor")
            {
                Ok(p) => p,
                Err(code) => return code,
            };
            let Some(path) = devcroft::vm::RuntimeGrantStore::user_grants_path() else {
                eprintln!(
                    "devcroft runtime grant-trusted-editor: HOME or XDG_CONFIG_HOME must be set"
                );
                return 1;
            };
            let mut store = match devcroft::vm::RuntimeGrantStore::load_from(&path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("devcroft runtime grant-trusted-editor: {e}");
                    return i32::from(e.layer().exit_code());
                }
            };
            store.grant_trusted_editor(&project, devcroft::vm::current_grant_timestamp());
            if let Err(e) = store.save(&path) {
                eprintln!("devcroft runtime grant-trusted-editor: {e}");
                return i32::from(e.layer().exit_code());
            }
            println!(
                "devcroft: granted trusted-editor (Remote-SSH) access to {} without elevating runtime execution to native (saved in {})",
                project.as_path().display(),
                path.display()
            );
            0
        }
        "install-local" => {
            const SUB_USAGE: &str = "devcroft runtime install-local: usage: devcroft runtime install-local --helper <path> --kernel <path> --initramfs <path> --runtime <path> [--workload <path>] [--prep-image <path> --store-seed <path>] [--version <ver>] [--out <dir>]";
            let mut helper: Option<std::path::PathBuf> = None;
            let mut kernel: Option<std::path::PathBuf> = None;
            let mut initramfs: Option<std::path::PathBuf> = None;
            let mut runtime_image: Option<std::path::PathBuf> = None;
            let mut workload: Option<std::path::PathBuf> = None;
            let mut data_seed: Option<std::path::PathBuf> = None;
            let mut preparation_image: Option<std::path::PathBuf> = None;
            let mut store_seed: Option<std::path::PathBuf> = None;
            let mut version = "local-1".to_string();
            let mut out_dir: Option<std::path::PathBuf> = None;
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--helper" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        helper = Some(std::path::PathBuf::from(v));
                    }
                    "--kernel" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        kernel = Some(std::path::PathBuf::from(v));
                    }
                    "--initramfs" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        initramfs = Some(std::path::PathBuf::from(v));
                    }
                    "--runtime" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        runtime_image = Some(std::path::PathBuf::from(v));
                    }
                    "--workload" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        workload = Some(std::path::PathBuf::from(v));
                    }
                    "--data-seed" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        data_seed = Some(std::path::PathBuf::from(v));
                    }
                    "--prep-image" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        preparation_image = Some(std::path::PathBuf::from(v));
                    }
                    "--store-seed" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        store_seed = Some(std::path::PathBuf::from(v));
                    }
                    "--version" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        version = v.clone();
                    }
                    "--out" => {
                        let Some(v) = it.next() else {
                            eprintln!("{SUB_USAGE}");
                            return 2;
                        };
                        out_dir = Some(std::path::PathBuf::from(v));
                    }
                    _ => {
                        eprintln!("{SUB_USAGE}");
                        return 2;
                    }
                }
            }
            let (Some(helper), Some(kernel), Some(initramfs), Some(runtime_image)) =
                (helper, kernel, initramfs, runtime_image)
            else {
                eprintln!("{SUB_USAGE}");
                return 2;
            };
            let req = devcroft::vm::InstallLocalVmBundleRequest {
                helper,
                kernel,
                initramfs,
                runtime_image,
                workload,
                data_seed,
                preparation_image,
                store_seed,
                version,
                out_dir,
            };
            match devcroft::vm::install_local_vm_bundle(&req) {
                Ok(summary) => {
                    println!(
                        "devcroft: installed VM bundle '{}'{}, ({}) at {}",
                        summary.manifest_version,
                        if summary.has_workload {
                            " (+workload)"
                        } else {
                            ""
                        },
                        summary.target.as_str(),
                        summary.manifest_path.display()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("devcroft runtime install-local: {e}");
                    e.exit_code()
                }
            }
        }
        "export-disk" => {
            const SUB_USAGE: &str = "devcroft runtime export-disk: usage: devcroft runtime export-disk [name] --out <path>";
            let mut out_path: Option<std::path::PathBuf> = None;
            let mut name_args: Vec<String> = Vec::new();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if a == "--out" {
                    let Some(v) = it.next() else {
                        eprintln!("{SUB_USAGE}");
                        return 2;
                    };
                    out_path = Some(std::path::PathBuf::from(v));
                } else if let Some(v) = a.strip_prefix("--out=") {
                    out_path = Some(std::path::PathBuf::from(v));
                } else if a.starts_with('-') {
                    eprintln!("{SUB_USAGE}");
                    return 2;
                } else {
                    name_args.push(a.clone());
                }
            }
            let Some(out_path) = out_path else {
                eprintln!("{SUB_USAGE}");
                return 2;
            };
            let name = match resolve_name_arg(&name_args, SUB_USAGE, "runtime export-disk") {
                Ok(n) => n,
                Err(code) => return code,
            };
            match devcroft::vm::export_vm_disk(&name, &out_path) {
                Ok(bytes) => {
                    println!(
                        "devcroft: exported {bytes} bytes of verified private disk for '{name}' to {}",
                        out_path.display()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("devcroft runtime export-disk: {e}");
                    e.exit_code()
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

/// `devcroft policy --render [--backend nono] [name]` (policy spec's
/// "Inspectable policy" requirement).
fn cli_policy(args: &[String]) -> i32 {
    const USAGE: &str =
        "devcroft policy: usage: devcroft policy --render [--backend nono] [--vm] [name]";
    let mut render = false;
    let mut vm_mode = false;
    let mut name_arg: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--render" => render = true,
            "--vm" => vm_mode = true,
            "--backend" => match it.next().map(String::as_str) {
                Some("nono") => {}
                _ => {
                    eprintln!("devcroft policy: --backend only supports 'nono' in MVP");
                    return 2;
                }
            },
            flag if flag.starts_with('-') => {
                eprintln!("{USAGE}");
                return 2;
            }
            _ if name_arg.is_none() => name_arg = Some(a.clone()),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }
    if render == diff {
        eprintln!("{USAGE}");
        return 2;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft policy: cannot determine current directory: {e}");
            return 1;
        }
    };

    if diff {
        if own_sandbox_dir().is_some() {
            eprintln!(
                "devcroft policy: config: `--diff` compares the recorded policy against the \
                 host's `devcroft.toml`, which is masked inside a sandbox; run `devcroft policy --diff` on the host"
            );
            return 2;
        }
        let (manifest, project_root) =
            match resolve_manifest_strict_with_root(name_arg.as_deref(), &cwd, "policy") {
                Ok(v) => v,
                Err(code) => return code,
            };
        let paths = match devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("devcroft policy: state: {e}");
                return 1;
            }
        };
        let meta = match devcroft::lifecycle::read_meta(&paths.meta) {
            Ok(Some(m)) => m,
            Ok(None) => {
                eprintln!(
                    "devcroft policy: config: sandbox '{}' has no recorded generation yet; \
                     run `devcroft up` before `devcroft policy --diff`",
                    manifest.sandbox.name
                );
                return 2;
            }
            Err(e) => {
                eprintln!("devcroft policy: state: reading meta.json: {e}");
                return 1;
            }
        };
        let expected_digest = match meta.policy_digest.as_deref() {
            Some(d) => d,
            None => {
                eprintln!(
                    "devcroft policy: config: sandbox '{}' has no recorded policy digest; \
                     run `devcroft up --recreate` to record a verified policy artifact",
                    manifest.sandbox.name
                );
                return 2;
            }
        };
        let artifact_path = devcroft::services::policy_artifact(
            std::path::Path::new(&meta.project_root),
            &manifest.sandbox.name,
        );
        let raw_artifact = match std::fs::read(&artifact_path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!(
                    "devcroft policy: config: recorded policy artifact {} is unavailable ({e}); \
                     refusing to diff desired against desired",
                    artifact_path.display()
                );
                return 2;
            }
        };
        let actual_digest = devcroft::lifecycle::policy_digest(&raw_artifact);
        if actual_digest != expected_digest {
            eprintln!(
                "devcroft policy: config: recorded policy artifact {} digest mismatch; \
                 run `devcroft up --recreate` to refresh it",
                artifact_path.display()
            );
            return 2;
        }
        let recorded_artifact: devcroft::services::PolicyArtifact =
            match serde_json::from_slice(&raw_artifact) {
                Ok(a) => a,
                Err(e) => {
                    eprintln!(
                        "devcroft policy: state: parsing {}: {e}",
                        artifact_path.display()
                    );
                    return 1;
                }
            };

        let loaded = match devcroft::config::load_verified_at(&project_root) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("devcroft policy: config: {e}");
                return 2;
            }
        };
        let mut effective = match devcroft::trust::admit_read_only(
            &loaded,
            devcroft::trust::default_has_own_netns(),
        ) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("devcroft policy: config: trust admission: {e}");
                return 2;
            }
        };
        effective.manifest.sandbox.name = manifest.sandbox.name.clone();
        let desired = devcroft::policy::compile_effective(&effective);
        print!(
            "{}",
            devcroft::policy::diff_labeled(&recorded_artifact.policy, &desired)
        );
        return 0;
    }
    // Inside a sandbox, read the recorded effective policy artifact directly —
    // never open `devcroft.toml`, which is masked/denied inside sandboxes
    // (`add-manifest-approval` D9, Task 4.4).
    if let Some(dir) = own_sandbox_dir() {
        let artifact_path = dir.join("policy.json");
        let artifact: devcroft::services::PolicyArtifact = match std::fs::read(&artifact_path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "devcroft policy: incomplete: inside sandbox, its policy record {} gave: {e}",
                    artifact_path.display()
                );
                return 1;
            }
        };
        eprintln!(
            "devcroft policy: from this sandbox's own record, {}",
            artifact_path.display()
        );
        print!("{}", devcroft::policy::render(&artifact.policy));
        let provider_kind = artifact
            .provider
            .as_deref()
            .and_then(|p| devcroft::provider::ProviderKind::from_name(p).ok());
        print!(
            "{}",
            devcroft::policy::render_provisioning(
                &artifact
                    .policy
                    .for_provisioning(&artifact.policy.provisioning_network_allow),
                provider_kind,
            )
        );
        if matches!(artifact.provider.as_deref(), Some("mise" | "pixi")) {
            println!(
                "\nmaterialization: recorded with the object in the host's store, which this \
                 sandbox does not show; run `devcroft policy --render` on the host"
            );
        }
        return 0;
    }
    let (manifest, project_root) =
        match resolve_manifest_strict_with_root(name_arg.as_deref(), &cwd, "policy") {
            Ok(v) => v,
            Err(code) => return code,
        };
    if vm_mode
        || devcroft::vm::load_vm_instance(&manifest.sandbox.name)
            .ok()
            .flatten()
            .is_some()
    {
        let user_config = match devcroft::config::load_user_config() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("devcroft policy: {e}");
                return 2;
            }
        };
        let access = match vm_user_access(&project_root, user_config, false) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("devcroft policy: {e}");
                return 2;
            }
        };
        return match devcroft::vm::render_vm_policy_plan(
            &manifest.sandbox.name,
            &project_root,
            manifest.network.default == devcroft::config::NetworkDefault::Allow,
            &manifest.network.allow,
            &manifest.env.forward,
            &access.brokers,
            &access.credentials,
            devcroft::vm::DEFAULT_VM_VCPUS,
            devcroft::vm::DEFAULT_VM_MEMORY_MIB,
            access.trusted_manifest_sha256.is_some(),
        ) {
            Ok(plan) => {
                print!("{plan}");
                for what in &access.withheld {
                    println!("  withheld: {what} (untrusted checkout; run `devcroft trust`)");
                }
                0
            }
            Err(e) => {
                eprintln!("devcroft policy: {e}");
                e.exit_code()
            }
        };
    }
    let (compiled, fidelity) = compile_with_provider_grants(&manifest, &project_root);
    // Said, never implied: a rendering missing what `up` added is not the
    // policy, and printing it as one is the bug this exists to prevent. It is
    // still printed, since most of it is right, but the exit status says it
    // is not the whole, for a caller that reads only stdout and the status.
    let incomplete = fidelity.incomplete();
    if let Some(why) = &incomplete {
        eprintln!("devcroft policy: incomplete: {why}");
    }
    if let Fidelity::FromArtifact(path) = &fidelity {
        eprintln!(
            "devcroft policy: from this sandbox's own record, {}",
            path.display()
        );
    }
    // Validate D3 (project root vs baseline denials), D11 (effective-grant
    // overlaps), and `to_capability_set` before rendering whenever we compiled
    // from the manifest rather than reading a verified recorded artifact or
    // reporting an incomplete artifact.
    if !fidelity.is_verified_artifact() && incomplete.is_none() {
        if let Err(e) = devcroft::policy::check_project_root_against_baseline_denials(&project_root)
        {
            eprintln!("devcroft policy: config: {e}");
            return 2;
        }
        if let Err(overlap) = compiled.check_effective_grants(&project_root) {
            let (layer, code) = match overlap.layer() {
                devcroft::policy::OverlapLayer::Config => ("config", 2),
                devcroft::policy::OverlapLayer::Provider => ("provider", 3),
                devcroft::policy::OverlapLayer::Backend => ("backend", 4),
            };
            eprintln!("devcroft policy: {layer}: {overlap}");
            return code;
        }
        if let Err(e) = compiled
            .to_capability_plan()
            .to_capability_set(&project_root)
        {
            eprintln!("devcroft policy: {e}");
            return 2;
        }
    }
    print!("{}", devcroft::policy::render(&compiled));
    print!("{}", render_provisioning_of(&compiled, &manifest));
    let materialized = print_materialization_of(&manifest);
    if incomplete.is_some() || !materialized {
        1
    } else {
        0
    }
}

/// The materialization section of `policy --render`
/// (`add-confined-materialization` 1.6): the policy the installer of this
/// sandbox's mise or pixi object ran under, as recorded with the object, so
/// what is shown is what was applied. Nothing for other providers. False
/// when a record exists but can't be read: the rendering is then incomplete,
/// and the exit status says so, as for the runtime policy.
fn print_materialization_of(manifest: &devcroft::config::Manifest) -> bool {
    let provider = manifest.env.provider.as_str();
    if !matches!(provider, "mise" | "pixi") {
        return true;
    }
    let none = |why: &str| println!("\nmaterialization: {why}");
    if own_sandbox_policy(&manifest.sandbox.name).is_some() {
        none(
            "recorded with the object in the host's store, which this sandbox does not \
             show; run `devcroft policy --render` on the host",
        );
        return true;
    }
    let meta = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten());
    let id = meta.and_then(|m| match provider {
        "mise" => m.mise_object_id,
        _ => m.pixi_object_id,
    });
    let Some(id) = id else {
        none("no object yet; `up` builds one and records the policy its installer ran under");
        return true;
    };
    match devcroft::provider::materialization_record(provider, &id) {
        Ok(Some(policy)) => {
            print!(
                "{}",
                devcroft::policy::render_materialization(&policy, provider)
            );
            if let Ok(cwd) = std::env::current_dir() {
                println!("materialization.pins:");
                print_pins(manifest, &cwd, "  ", ": pin: ");
            }
            true
        }
        Ok(None) => {
            none(&format!(
                "none recorded: this sandbox's {provider} object was installed host-side, \
                 before confined materialization"
            ));
            true
        }
        Err(e) => {
            eprintln!("devcroft policy: incomplete: materialization record: {e}");
            false
        }
    }
}

/// The provisioning section of `policy --render`, from the manifest's
/// `[provisioning.network]` over the runtime policy's filesystem.
fn render_provisioning_of(
    compiled: &devcroft::policy::CompiledPolicy,
    manifest: &devcroft::config::Manifest,
) -> String {
    devcroft::policy::render_provisioning(
        &compiled.for_provisioning(&compiled.provisioning_network_allow),
        devcroft::provider::ProviderKind::from_name(&manifest.env.provider).ok(),
    )
}

/// `policy --render` and `why` are otherwise pure functions of the
/// manifest (`policy::compile`'s own doc comment guarantees this), but a
/// provider's store grants can only be known by actually running the
/// provider — something neither command does. This folds in whatever
/// grants the last successful `up` recorded (`lifecycle::state::Meta`,
/// add-nix-provider task 3.4), so a project that has never been `up`
/// simply shows no provider grants yet, exactly as if the provider had
/// resolved to none.
fn compile_with_provider_grants(
    manifest: &devcroft::config::Manifest,
    project_root: &std::path::Path,
) -> (devcroft::policy::CompiledPolicy, Fidelity) {
    let compiled = match devcroft::config::load_verified_at(project_root).and_then(|loaded| {
        devcroft::trust::admit_read_only(&loaded, devcroft::trust::default_has_own_netns())
            .map_err(|e| devcroft::config::ConfigError::Parse(e.to_string()))
    }) {
        Ok(mut eff) => {
            eff.manifest.sandbox.name = manifest.sandbox.name.clone();
            devcroft::policy::compile_effective(&eff)
        }
        Err(_) => devcroft::policy::compile(manifest),
    };
    // Inside this sandbox, the state dir is absent (the mount view never
    // contains it) or denied, so its record cannot be read and "not found"
    // would read as "no sandbox". The sandbox's own copy is what answers.
    if let Some(artifact) = own_sandbox_policy(&manifest.sandbox.name) {
        return match std::fs::read(&artifact)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(policy) => (policy, Fidelity::FromArtifact(artifact)),
            Err(e) => (
                compiled,
                Fidelity::Unreadable(format!(
                    "inside sandbox '{}', its policy record {} gave: {e}; \
                     `devcroft up --recreate` from the host writes it again",
                    manifest.sandbox.name,
                    artifact.display()
                )),
            ),
        };
    }
    let Ok(paths) = devcroft::lifecycle::StatePaths::new(&manifest.sandbox.name) else {
        return (compiled, Fidelity::NoSandbox);
    };
    let meta = match devcroft::lifecycle::read_meta(&paths.meta) {
        Ok(Some(meta)) => meta,
        // The common case, and its output stays exactly as it was: no
        // sandbox, so the manifest is the whole policy. When the user config
        // selects `[agent]`, fold that read-only prediction without fetching or
        // invoking credential commands.
        Ok(None) => {
            return (
                fold_selected_agent_no_meta(compiled, manifest, project_root),
                Fidelity::NoSandbox,
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return (
                compiled,
                Fidelity::Malformed(format!("{}: {e}", paths.meta.display())),
            );
        }
        Err(e) => {
            return (
                compiled,
                Fidelity::Unreadable(format!("{}: {e}", paths.meta.display())),
            );
        }
    };
    // The artifact this record's `up` wrote, when its digest proves it is
    // that `up`'s: `up`'s own compiled policy, so it agrees with what the
    // backend got, and with the in-sandbox answer, where the reconstruction
    // below misses the keeper binary's grant.
    let artifact = devcroft::services::policy_artifact(
        std::path::Path::new(&meta.project_root),
        &manifest.sandbox.name,
    );
    let artifact_reason = match &meta.policy_digest {
        None => Some(format!(
            "the running sandbox's state names no policy digest for {}; run `devcroft up --recreate` to write it again",
            artifact.display()
        )),
        Some(digest) => match std::fs::read(&artifact) {
            Ok(bytes) => {
                if devcroft::lifecycle::policy_digest(&bytes) != *digest {
                    Some(format!(
                        "policy artifact {} does not match the running sandbox's recorded digest; run `devcroft up --recreate` to write it again",
                        artifact.display()
                    ))
                } else {
                    match serde_json::from_slice(&bytes) {
                        Ok(policy) => return (policy, Fidelity::VerifiedArtifact),
                        Err(e) => Some(format!(
                            "policy artifact {} is not valid JSON ({e}); run `devcroft up --recreate` to write it again",
                            artifact.display()
                        )),
                    }
                }
            }
            Err(e) => Some(format!(
                "policy artifact {} could not be read ({e}); run `devcroft up --recreate` to write it again",
                artifact.display()
            )),
        },
    };
    let compiled = compiled
        .with_provider_grants(
            provider_static_name(&manifest.env.provider),
            &meta.read_only_grants,
        )
        .with_trust_store(&meta.trust_store);
    // The tooling layer's grant, as `up` compiled it (`Origin::Tools`).
    let compiled = match meta.tools.as_ref().and_then(|t| {
        devcroft::provider::ProviderKind::from_name(&t.provider)
            .ok()
            .map(|kind| (kind.static_name(), &t.grants))
    }) {
        Some((origin, grants)) => compiled.with_tools_grants(origin, grants),
        None => compiled,
    };
    // The runtime directory's grant, at the generation `up` started with
    // (`add-own-userland`, `pin-runtime-artifact-binary`, `Origin::Runtime`).
    let compiled = match meta.runtime_generation {
        Some(generation) => {
            let artifact_dir = devcroft::services::artifact_dir(
                std::path::Path::new(&meta.project_root),
                &manifest.sandbox.name,
            );
            if let Some(id) = meta.runtime_object_id.as_deref()
                && let Ok(object_dir) = devcroft::provider::runtime_object_dir(id)
            {
                compiled
                    .with_runtime_dirs(&artifact_dir, generation, false)
                    .with_runtime_object(&object_dir, &meta.runtime_host_libraries, generation)
            } else {
                compiled.with_runtime_dirs(
                    &artifact_dir,
                    generation,
                    devcroft::runtime::redirect::available()
                        && devcroft::provider::ProviderKind::from_name(&manifest.env.provider)
                            .is_ok_and(|kind| kind.native().is_none()),
                )
            }
        }
        None => compiled,
    };
    let compiled = match &meta.macos_sdk_grant {
        Some(sdk) => compiled.with_macos_sdk_grant(sdk.clone()),
        None => compiled,
    };
    let compiled = match &meta.brew_prefix {
        Some(prefix) => compiled.with_brew_prefix(prefix.clone()),
        None => compiled,
    };
    let compiled = compiled.with_brew_hosts(&meta.brew_hosts);
    let compiled = match &meta.local_temp {
        Some(temp) => compiled.with_local_temp(std::path::Path::new(temp)),
        None => compiled,
    };
    let compiled = if meta.own_procfs {
        compiled.with_own_procfs()
    } else {
        compiled
    };
    let compiled = match &meta.identity {
        Some(identity) => compiled.with_identity(&identity.write),
        None => compiled,
    };
    let compiled = match &meta.sandbox_identity {
        Some(id) => compiled.with_sandbox_identity(id.clone()),
        None => compiled,
    };
    // Reporting, as `up` recorded it (`add-runtime-provenance`).
    let compiled = compiled.with_base_runtime(meta.base_runtime.clone());
    // Same live-only caveat as the provider grants just above: `compile`
    // alone has no way to know the proxy's port, since knowing it means
    // an `up` actually ran one. `meta.proxy_port` is `None` for a
    // sandbox that never wanted filtering, so this is a no-op there.
    let compiled = match meta.proxy_port {
        Some(port) => compiled.with_proxy_port(port).with_brokers(&meta.brokers),
        None => compiled,
    };
    let compiled = match &meta.agent_state {
        devcroft::lifecycle::AgentMetaState::Selected(rec) => {
            let agent_content_dir = devcroft::agent_package::AgentStore::open_default()
                .ok()
                .map(|store| store.root().join(&rec.object_id).join("content"))
                .filter(|p| p.is_dir());
            let sandbox_home = devcroft::services::artifact_dir(
                std::path::Path::new(&meta.project_root),
                &manifest.sandbox.name,
            )
            .join("home");
            compiled
                .with_agent(
                    devcroft::policy::leak_origin_name(&rec.recipe),
                    agent_content_dir.as_deref(),
                    &rec.resolved_recipe.requires.system_data,
                    &sandbox_home,
                    &rec.resolved_recipe.hosts,
                    &rec.resolved_recipe.launch_env,
                )
                .with_agent_shell(
                    devcroft::policy::leak_origin_name(&rec.recipe),
                    &rec.resolved_recipe.requires.shell_env,
                    meta.agent_shell.as_deref(),
                )
        }
        _ => compiled,
    };
    // Service ports from the provider's declarations, recorded by `up` for
    // exactly this: the backend got them, so `--render` shows them.
    let compiled = compiled.with_service_ports(meta.service_ports.iter().copied());
    // The allocated ports `up` recorded (`add-port-allocation`): granted,
    // so shown, with the request each answers.
    let compiled = compiled.with_allocations(
        meta.allocations
            .iter()
            .map(|a| (a.service.clone(), a.var.clone(), a.port)),
    );
    // Same live-only caveat again, and required by the same invariant that
    // motivates the two above: "nothing goes to the backend that cannot be
    // shown via `policy --render`". `up` grants the service supervisor's
    // own socket so it can bind it inside the sandbox
    // (`add-macos-unix-socket-scoping`), so a running sandbox with
    // services must render that grant rather than hide it. Reconstructed
    // from `Meta` — the same source, and the same path function, `up`
    // itself used.
    let compiled = if meta.declared_services.is_empty() {
        compiled
    } else {
        compiled.with_unix_socket_bind(
            devcroft::services::socket_path(
                std::path::Path::new(&meta.project_root),
                &manifest.sandbox.name,
            )
            .to_string_lossy()
            .into_owned(),
            devcroft::policy::Origin::Baseline,
        )
    };
    let healthy = matches!(
        devcroft::lifecycle::health(&paths),
        Ok(devcroft::lifecycle::Health::Healthy(_))
    );
    let fidelity = if healthy {
        Fidelity::ArtifactUnverified(artifact_reason.unwrap_or_else(|| {
            format!(
                "policy artifact {} could not be verified",
                artifact.display()
            )
        }))
    } else {
        Fidelity::RebuiltStopped
    };
    (compiled, fidelity)
}

/// Folds the user-configured `[agent]` into an unstarted sandbox's policy on a
/// strictly read-only basis (never downloads artifacts or invokes credential
/// commands).
fn fold_selected_agent_no_meta(
    mut compiled: devcroft::policy::CompiledPolicy,
    manifest: &devcroft::config::Manifest,
    project_root: &std::path::Path,
) -> devcroft::policy::CompiledPolicy {
    let Ok(uc) = devcroft::config::load_user_config() else {
        return compiled;
    };
    let Some(ref sel) = uc.agent else {
        return compiled;
    };
    let Ok(host) = devcroft::agent_package::HostPlatform::current() else {
        return compiled;
    };
    let Ok(catalog) = devcroft::agent_package::Catalog::load() else {
        return compiled;
    };
    let Ok(loaded) = catalog.find(&sel.name, sel.version.as_deref()) else {
        return compiled;
    };
    let auth_mode = devcroft::agent_package::select_auth_mode(loaded, None, false, None, Some(sel));
    let Ok(resolved) = loaded.resolve(&host.platform_id, Some(&auth_mode)) else {
        return compiled;
    };
    let sandbox_home =
        devcroft::services::artifact_dir(project_root, &manifest.sandbox.name).join("home");
    compiled = compiled
        .with_agent(
            devcroft::policy::leak_origin_name(&resolved.name),
            None,
            &resolved.requires.system_data,
            &sandbox_home,
            &resolved.hosts,
            &resolved.launch_env,
        )
        .with_agent_shell(
            devcroft::policy::leak_origin_name(&resolved.name),
            &resolved.requires.shell_env,
            None,
        );
    if resolved.auth_mode == "api-key"
        && let Some(ref rb) = resolved.auth.broker
    {
        let mut brokers = uc.brokers.clone();
        if !brokers
            .iter()
            .any(|b| b.host.eq_ignore_ascii_case(&rb.host) || b.env == rb.env)
        {
            brokers.push(devcroft::config::BrokerDecl {
                host: rb.host.clone(),
                header: rb.header.clone(),
                env: rb.env.clone(),
                endpoint_env: rb.endpoint_env.clone(),
                placeholder: rb.placeholder.clone(),
            });
        }
        compiled = compiled.with_brokers(&brokers);
    }
    compiled
}

/// Whether a policy `why` or `policy --render` reconstructed is the whole of
/// what the backend was given (`fix-silent-policy-degradation`). The
/// manifest alone is not, once a sandbox exists: the provider's store
/// grants, the proxy port and the services socket are known only to `up`.
/// The first version returned the manifest-only policy from one `else` arm
/// for every reason the record could not be had, and inside a sandbox that
/// meant `why` answered `DENIED` for the provider's own store, exit 0.
enum Fidelity {
    /// Verified from the sandbox's recorded artifact on disk.
    VerifiedArtifact,
    /// Reconstructed from meta/manifest when the sandbox is stopped.
    RebuiltStopped,
    /// No sandbox exists, so the manifest is the whole policy.
    NoSandbox,
    /// Read from the sandbox's own copy, as `up` compiled it.
    FromArtifact(std::path::PathBuf),
    /// A running generation's policy artifact could not be verified.
    ArtifactUnverified(String),
    /// A sandbox exists, but its record could not be read: incomplete.
    Unreadable(String),
    /// Its record is there but not valid: incomplete, and a different fix.
    Malformed(String),
}

impl Fidelity {
    /// Whether this policy was read verbatim from a verified policy artifact.
    fn is_verified_artifact(&self) -> bool {
        matches!(self, Fidelity::VerifiedArtifact | Fidelity::FromArtifact(_))
    }

    /// Why the policy is incomplete, or `None` when it is whole.
    fn incomplete(&self) -> Option<String> {
        match self {
            Fidelity::VerifiedArtifact
            | Fidelity::RebuiltStopped
            | Fidelity::NoSandbox
            | Fidelity::FromArtifact(_) => None,
            Fidelity::ArtifactUnverified(why) => Some(why.clone()),
            Fidelity::Unreadable(why) => Some(format!(
                "this sandbox's recorded grants could not be read ({why}), so this answer \
                 covers only the manifest: the provider's store, the proxy port and the \
                 service socket are missing from it"
            )),
            Fidelity::Malformed(why) => Some(format!(
                "this sandbox's record is not valid ({why}), so this answer covers only \
                 the manifest; `devcroft up` writes it again"
            )),
        }
    }
}

/// The policy artifact of the sandbox this process is running in, if it is
/// running in sandbox `name`: there, `HOME` is that sandbox's own home,
/// `<project>/.devcroft/<name>/home`, which devcroft sets and nothing else
/// does, and the artifact sits beside it. On the host `HOME` is the user's,
/// so this is `None` and a leftover artifact from a removed sandbox is never
/// read in place of a record that says there is no sandbox.
fn own_sandbox_policy(_name: &str) -> Option<std::path::PathBuf> {
    own_sandbox_dir().map(|dir| dir.join("policy.json"))
}

/// The directory of the sandbox this process runs in, beside its home:
/// `<project>/.devcroft/<x>/`, found from `HOME` (`own_sandbox_policy`'s
/// rule). `None` outside any sandbox.
fn own_sandbox_dir() -> Option<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    let dir = home.parent()?;
    // Any `.devcroft/<x>/home`, not only the manifest's name: a fleet agent's
    // home is `.devcroft/<agent id>/home` while its manifest names the
    // project's sandbox, and the first version, matching the name, did not
    // recognise an agent as inside anything (adversarial review). `HOME`
    // already says which sandbox this is; the name adds nothing to that.
    let is_own = home.file_name()? == "home"
        && dir.parent()?.file_name()? == devcroft::services::ARTIFACT_DIR;
    is_own.then(|| dir.to_path_buf())
}

/// `devcroft agent …`, run inside a sandbox: what the agent reports about
/// its own work (`fleet::report`). Written beside its home, needing no
/// grant; shown by `fleet ls`/`inspect` as reported, never as observed.
fn cli_agent(args: &[String]) -> i32 {
    use devcroft::fleet::report::{self, Claim, ClaimOutcome, Note};
    const USAGE: &str = "devcroft agent: usage:\n  \
        on host:         devcroft agent list | install <recipe> [--version <v>] | uninstall <recipe> [--version <v>] | run [<recipe>] [--sandbox <name>] | acp [<recipe>] [--sandbox <name>] [--print-config [zed]]\n  \
        inside sandbox:  devcroft agent attention <message> | attention --clear | progress <message> | done [message] | failed [message] | hook claude-code";
    let (verb, rest) = match args.split_first() {
        Some((v, rest)) => (v.as_str(), rest),
        None => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    if matches!(verb, "list" | "install" | "uninstall" | "run" | "acp") {
        if own_sandbox_dir().is_some() {
            eprintln!(
                "devcroft agent: config: `agent {verb}` is a host command and cannot run inside a sandbox"
            );
            return 2;
        }
        return match verb {
            "list" => cli_agent_list(rest),
            "install" => cli_agent_install(rest),
            "uninstall" => cli_agent_uninstall(rest),
            "run" => cli_agent_run(rest),
            "acp" => cli_agent_acp(rest),
            _ => unreachable!(),
        };
    }

    if !matches!(verb, "attention" | "progress" | "done" | "failed" | "hook") {
        eprintln!("{USAGE}");
        return 2;
    }

    let Some(dir) = own_sandbox_dir() else {
        eprintln!(
            "devcroft agent: config: not inside a devcroft sandbox (HOME is not a sandbox's \
             home, `.devcroft/<name>/home`)"
        );
        return 2;
    };
    let task = std::env::var(report::TASK_ENV).ok();
    let now = report::now_unix();
    if verb == "hook" {
        return agent_hook(&dir, rest);
    }
    let message = rest.join(" ");
    let note = || Note {
        message: message.clone(),
        at_unix: now,
    };
    let claim = |outcome| Claim {
        outcome,
        message: (!message.is_empty()).then(|| message.clone()),
        at_unix: now,
    };
    let change: Box<dyn FnOnce(&mut report::Report)> = match verb {
        "attention" if rest == ["--clear"] => Box::new(|r| r.attention = None),
        "attention" if !message.is_empty() => Box::new(|r| r.attention = Some(note())),
        "progress" if !message.is_empty() => Box::new(|r| r.progress = Some(note())),
        "done" => Box::new(|r| r.claim = Some(claim(ClaimOutcome::Done))),
        "failed" => Box::new(|r| r.claim = Some(claim(ClaimOutcome::Failed))),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let file = dir.join(devcroft::services::RUN_DIR).join(report::FILE);
    match report::update(&file, task.as_deref(), change) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("devcroft agent: writing {}: {e}", file.display());
            1
        }
    }
}

fn cli_agent_run(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft agent run: usage: devcroft agent run [<recipe>] [--sandbox <name>] [-- <args>...]";
    let mut recipe_arg: Option<String> = None;
    let mut sandbox_flag: Option<String> = None;
    let mut extra_args: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            extra_args.extend(args[i + 1..].iter().cloned());
            break;
        }
        if a == "--help" || a == "-h" {
            println!("{USAGE}");
            return 0;
        }
        if a == "--sandbox" {
            let Some(val) = args.get(i + 1) else {
                eprintln!("{USAGE}");
                return 2;
            };
            if sandbox_flag.is_some() {
                eprintln!("{USAGE}");
                return 2;
            }
            sandbox_flag = Some(val.clone());
            i += 2;
            continue;
        }
        if let Some(val) = a.strip_prefix("--sandbox=") {
            if sandbox_flag.is_some() {
                eprintln!("{USAGE}");
                return 2;
            }
            sandbox_flag = Some(val.to_string());
            i += 1;
            continue;
        }
        if a.starts_with('-') {
            eprintln!("{USAGE}");
            return 2;
        }
        if recipe_arg.is_none() {
            recipe_arg = Some(a.to_string());
            i += 1;
        } else {
            eprintln!("{USAGE}");
            return 2;
        }
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft agent run: cannot determine current directory: {e}");
            return 1;
        }
    };
    let target = match devcroft::agent_package::resolve_target(
        &devcroft::agent_package::TargetResolveRequest {
            sandbox: sandbox_flag.as_deref(),
            cwd: &cwd,
            state_root: None,
        },
    ) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };
    let user_config = match devcroft::config::load_user_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("devcroft agent run: config: {e}");
            return 2;
        }
    };
    let catalog = match devcroft::agent_package::Catalog::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };
    let host = match devcroft::agent_package::HostPlatform::current() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };
    let paths = match devcroft::lifecycle::StatePaths::new(&target.sandbox_name) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("devcroft agent run: config: {e}");
            return 2;
        }
    };
    let healthy = matches!(
        devcroft::lifecycle::health(&paths),
        Ok(devcroft::lifecycle::Health::Healthy(_))
    );

    let action = match devcroft::agent_package::plan_agent_run(
        &target,
        recipe_arg.as_deref(),
        &cwd,
        &user_config,
        &catalog,
        &host,
        healthy,
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };

    let (recorded, stripped_runtime_env, agent_shell) = match action {
        devcroft::agent_package::AgentRunAction::UseHealthy { recorded } => {
            if let Some(meta) = devcroft::lifecycle::read_meta(&paths.meta).ok().flatten()
                && let Err(msg) = devcroft::trust::check_attach(&target.sandbox_name, &cwd, &meta)
            {
                eprintln!("devcroft agent run: config: {msg}");
                return 2;
            }
            let (stripped, agent_shell) = devcroft::lifecycle::read_meta(&paths.meta)
                .ok()
                .flatten()
                .map(|m| (m.agent_stripped_runtime_env, m.agent_shell))
                .unwrap_or_default();
            (*recorded, stripped, agent_shell)
        }
        devcroft::agent_package::AgentRunAction::StartFresh { .. }
        | devcroft::agent_package::AgentRunAction::StartStopped => {
            let up_flags = match action {
                devcroft::agent_package::AgentRunAction::StartFresh { up_flags } => up_flags,
                _ => devcroft::agent_package::AgentCliFlags::default(),
            };
            let tools = match devcroft::tooling::select(None, &user_config) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("devcroft agent run: provider: {e}");
                    return 3;
                }
            };
            let agent_opts = devcroft::lifecycle::UpAgentOptions {
                flags: &up_flags,
                user_config: &user_config,
                catalog: &catalog,
                cwd: &cwd,
                manifest_sandbox_name: &target.manifest_sandbox_name,
                materialize_opts: Default::default(),
                store: None,
                credential_opts: None,
            };
            if let Err(e) = devcroft::lifecycle::up(
                &target.manifest,
                &target.project_root,
                &devcroft::lifecycle::UpOptions {
                    recreate: false,
                    skip_hooks: false,
                    tools: tools.as_ref(),
                    credentials: &user_config.credentials,
                    brokers: &user_config.brokers,
                    agent: Some(&agent_opts),
                },
            ) {
                eprintln!("devcroft agent run: {e}");
                return up_error_code(&e);
            }
            let meta = match devcroft::lifecycle::read_meta(&paths.meta) {
                Ok(Some(m)) => m,
                Ok(None) => {
                    eprintln!(
                        "devcroft agent run: sandbox `{}` has no recorded metadata after up",
                        target.sandbox_name
                    );
                    return 1;
                }
                Err(e) => {
                    eprintln!("devcroft agent run: reading meta: {e}");
                    return 1;
                }
            };
            let stripped = meta.agent_stripped_runtime_env;
            match meta.agent_state {
                devcroft::lifecycle::AgentMetaState::Selected(rec) => {
                    (*rec, stripped, meta.agent_shell)
                }
                _ => {
                    eprintln!(
                        "devcroft agent run: config: sandbox `{}` has no active agent after startup",
                        target.sandbox_name
                    );
                    return 2;
                }
            }
        }
    };

    let store = match devcroft::agent_package::AgentStore::open_default() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };
    let (content_dir, _lease) = match devcroft::agent_package::ensure_recorded_materialized(
        &store,
        &recorded,
        &Default::default(),
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };
    // A recipe that takes its broker endpoint as an argument gets it before
    // the user's own arguments (`add-agent-recipe-matrix` D3).
    let endpoint_args = match devcroft::lifecycle::read_meta(&paths.meta) {
        Ok(Some(meta)) => match devcroft::agent_package::broker_endpoint_args(
            &recorded,
            &meta.brokers,
            meta.proxy_port,
        ) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("devcroft agent run: {e}");
                return e.exit_code();
            }
        },
        Ok(None) => Vec::new(),
        Err(e) => {
            eprintln!("devcroft agent run: reading meta: {e}");
            return 5;
        }
    };
    let extra_args =
        devcroft::agent_package::agent_run_extra_args(&recorded, endpoint_args, extra_args);
    let (cmd, argv) = match devcroft::agent_package::resolve_interactive_argv(
        &content_dir,
        &recorded,
        &extra_args,
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            return e.exit_code();
        }
    };

    let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let canon_root = target
        .project_root
        .canonicalize()
        .unwrap_or_else(|_| target.project_root.clone());
    let sandbox_cwd = if canon_cwd.starts_with(&canon_root) {
        canon_cwd
    } else {
        canon_root
    };
    let (launch_env, unset_env) = devcroft::agent_package::build_agent_launch_env(
        &recorded,
        &stripped_runtime_env,
        agent_shell.as_deref(),
    );
    let req = devcroft::exec::PtyExecRequest {
        cmd,
        args: argv,
        cwd: sandbox_cwd.to_string_lossy().into_owned(),
        env: launch_env,
        unset_env,
        temp_env: recorded.resolved_recipe.requires.temp_env.clone(),
    };
    match devcroft::exec::run_pty(&target.sandbox_name, &req) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("devcroft agent run: {e}");
            5
        }
    }
}

/// `devcroft agent acp [<recipe>] [--sandbox <name>] [--print-config [<editor>]]`
/// (`add-agent-editor-acp`): relays an editor's ACP client to the recorded
/// agent's ACP entrypoint in a sandbox that is already running. It never
/// starts, recreates or downloads anything and never runs a credential
/// command; `stdout` carries the agent's bytes and nothing of devcroft's.
fn cli_agent_acp(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft agent acp: usage: devcroft agent acp [<recipe>] [--sandbox <name>] [--print-config [zed]]";
    let mut recipe_arg: Option<String> = None;
    let mut sandbox_flag: Option<String> = None;
    let mut print_config: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--help" || a == "-h" {
            // Help goes to stderr: an editor may run this, and stdout is its stream.
            eprintln!("{USAGE}");
            return 0;
        }
        if a == "--sandbox" || a.starts_with("--sandbox=") {
            let val = match a.strip_prefix("--sandbox=") {
                Some(v) => v.to_string(),
                None => {
                    let Some(v) = args.get(i + 1) else {
                        eprintln!("{USAGE}");
                        return 2;
                    };
                    i += 1;
                    v.clone()
                }
            };
            if sandbox_flag.replace(val).is_some() {
                eprintln!("{USAGE}");
                return 2;
            }
            i += 1;
            continue;
        }
        if a == "--print-config" {
            if print_config.is_some() {
                eprintln!("{USAGE}");
                return 2;
            }
            let editor = match args.get(i + 1) {
                Some(e) if devcroft::agent_package::ACP_EDITORS.contains(&e.as_str()) => {
                    i += 1;
                    e.clone()
                }
                _ => "zed".to_string(),
            };
            print_config = Some(editor);
            i += 1;
            continue;
        }
        if a.starts_with('-') || recipe_arg.is_some() {
            eprintln!("{USAGE}");
            return 2;
        }
        recipe_arg = Some(a.to_string());
        i += 1;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft agent acp: cannot determine current directory: {e}");
            return 1;
        }
    };
    let target = match devcroft::agent_package::resolve_target(
        &devcroft::agent_package::TargetResolveRequest {
            sandbox: sandbox_flag.as_deref(),
            cwd: &cwd,
            state_root: None,
        },
    ) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("devcroft agent acp: {e}");
            return e.exit_code();
        }
    };
    let user_config = match devcroft::config::load_user_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("devcroft agent acp: config: {e}");
            return 2;
        }
    };
    let catalog = match devcroft::agent_package::Catalog::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("devcroft agent acp: {e}");
            return e.exit_code();
        }
    };

    if print_config.is_some() {
        return print_acp_config(&target, recipe_arg.as_deref(), &user_config, &catalog);
    }

    let paths = match devcroft::lifecycle::StatePaths::new(&target.sandbox_name) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("devcroft agent acp: config: {e}");
            return 2;
        }
    };
    let liveness = match devcroft::lifecycle::liveness(&paths) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("devcroft agent acp: keeper: cannot read sandbox state: {e}");
            return 5;
        }
    };
    let attach = match devcroft::agent_package::plan_agent_acp(
        &target,
        recipe_arg.as_deref(),
        &cwd,
        &user_config,
        &catalog,
        liveness,
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("devcroft agent acp: {e}");
            return e.exit_code();
        }
    };
    if let Some(meta) = &target.meta
        && let Err(msg) = devcroft::trust::check_attach(&target.sandbox_name, &cwd, meta)
    {
        eprintln!("devcroft agent acp: config: {msg}");
        return 2;
    }
    if let Some(note) = &attach.stale_note {
        eprintln!("devcroft agent acp: note: {note}");
    }
    let recorded = *attach.recorded;

    // The running sandbox's `Meta` references this object, so no sweep can
    // remove it; a missing one is a store fault, not something to fetch here.
    let store = match devcroft::agent_package::AgentStore::open_default() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("devcroft agent acp: {e}");
            return e.exit_code();
        }
    };
    let content_dir = store.root().join(&recorded.object_id).join("content");
    if !content_dir.is_dir() {
        eprintln!(
            "devcroft agent acp: provider: agent object `{}` for `{}` is missing from the store; \
             recreate the sandbox from a terminal with `devcroft up --recreate`",
            recorded.object_id, recorded.recipe
        );
        return 3;
    }
    if let Err(e) = devcroft::agent_package::check_qualified_object(
        &recorded,
        &store.root().join(&recorded.object_id),
    ) {
        eprintln!("devcroft agent acp: {e}");
        return e.exit_code();
    }
    let (cmd, argv) = match devcroft::agent_package::resolve_acp_argv(&content_dir, &recorded) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("devcroft agent acp: {e}");
            return e.exit_code();
        }
    };
    let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let canon_root = target
        .project_root
        .canonicalize()
        .unwrap_or_else(|_| target.project_root.clone());
    let sandbox_cwd = if canon_cwd.starts_with(&canon_root) {
        canon_cwd
    } else {
        canon_root
    };
    let (stripped_runtime_env, agent_shell) = target
        .meta
        .as_ref()
        .map(|m| (m.agent_stripped_runtime_env.clone(), m.agent_shell.clone()))
        .unwrap_or_default();
    let (launch_env, unset_env) = devcroft::agent_package::build_agent_launch_env(
        &recorded,
        &stripped_runtime_env,
        agent_shell.as_deref(),
    );
    let req = devcroft::exec::PipedExecRequest {
        cmd,
        args: argv,
        cwd: sandbox_cwd.to_string_lossy().into_owned(),
        env: launch_env,
        unset_env,
        temp_env: recorded.resolved_recipe.requires.temp_env.clone(),
        eof_grace: devcroft::agent_package::ACP_EOF_GRACE,
    };
    match devcroft::exec::run_piped(&target.sandbox_name, &req) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("devcroft agent acp: {e}");
            5
        }
    }
}

/// `agent acp --print-config`: the editor entry that runs `agent acp` for
/// this target through this binary's absolute path. Needs a recipe with an
/// ACP endpoint, from the command line, the sandbox's `Meta` or `[agent]`;
/// the sandbox need not be running.
fn print_acp_config(
    target: &devcroft::agent_package::ResolvedTarget,
    cli_recipe: Option<&str>,
    user_config: &devcroft::config::UserConfig,
    catalog: &devcroft::agent_package::Catalog,
) -> i32 {
    let recorded = target.meta.as_ref().and_then(|m| match &m.agent_state {
        devcroft::lifecycle::AgentMetaState::Selected(rec) => Some(rec.as_ref()),
        _ => None,
    });
    let recipe = cli_recipe
        .map(str::to_string)
        .or_else(|| recorded.map(|r| r.recipe.clone()))
        .or_else(|| user_config.agent.as_ref().map(|a| a.name.clone()));
    let Some(recipe) = recipe else {
        eprintln!(
            "devcroft agent acp: config: no agent recipe selected: pass `devcroft agent acp <recipe> --print-config`"
        );
        return 2;
    };
    let acp_ok = match recorded.filter(|r| r.recipe == recipe) {
        Some(r) => devcroft::agent_package::check_acp_recipe(&r.recipe, &r.resolved_recipe),
        None => match catalog.find(&recipe, None) {
            Ok(l) if l.acp && l.entrypoints.acp.is_some() => Ok(()),
            Ok(_) => Err(devcroft::agent_package::AgentPackageError::Config(format!(
                "recipe `{recipe}` has no ACP endpoint; use it from a terminal: devcroft agent run {recipe}"
            ))),
            Err(e) => Err(e),
        },
    };
    if let Err(e) = acp_ok {
        eprintln!("devcroft agent acp: {e}");
        return e.exit_code();
    }
    let exe = match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("devcroft agent acp: cannot resolve devcroft's own path: {e}");
            return 1;
        }
    };
    print!(
        "{}",
        devcroft::agent_package::zed_config(&exe, &recipe, &target.sandbox_name)
    );
    0
}

fn cli_agent_list(args: &[String]) -> i32 {
    if !args.is_empty() {
        eprintln!("devcroft agent list: usage: devcroft agent list");
        return 2;
    }
    let catalog = match devcroft::agent_package::Catalog::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("devcroft agent list: {e}");
            return e.exit_code();
        }
    };
    let qual = match devcroft::agent_qualification::QualificationRecord::embedded() {
        Ok(q) => q,
        Err(e) => {
            eprintln!("devcroft agent list: config: reading qualification record: {e}");
            return 2;
        }
    };
    let host = devcroft::agent_package::HostPlatform::current().ok();
    let store_entries = match devcroft::agent_package::list_store_state() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("devcroft agent list: {e}");
            return e.exit_code();
        }
    };
    let pins: Vec<&devcroft::agent_package::InstalledPin> =
        store_entries.iter().flat_map(|e| e.pins.iter()).collect();

    if catalog.recipes.is_empty() {
        println!("no agent recipes found");
        return 0;
    }

    for r in &catalog.recipes {
        let platforms: Vec<&str> = r.platforms.keys().map(String::as_str).collect();
        let auth_modes: Vec<String> = r
            .auth
            .keys()
            .map(|m| {
                if m == &r.default_auth {
                    format!("{m} (default)")
                } else {
                    m.clone()
                }
            })
            .collect();
        let acp_label = if r.acp { "yes" } else { "no" };

        let resolved_id = host
            .as_ref()
            .and_then(|h| r.resolve(&h.platform_id, None).ok())
            .map(|res| res.object_id());
        let src_label = r.source.display_label();
        let matched_pin = pins.iter().find(|p| {
            p.recipe == r.name
                && p.version == r.version
                && resolved_id
                    .as_deref()
                    .map_or_else(|| p.source == src_label, |id| p.object_id == id)
        });
        let cached = resolved_id.as_deref().is_some_and(|id| {
            store_entries
                .iter()
                .any(|e| e.object_id == id && e.published)
        });
        let install_state = match (matched_pin, cached) {
            (Some(pin), _) => format!("pinned ({})", &pin.object_id[..12]),
            (None, true) => "cached (unpinned)".to_string(),
            (None, false) => "not installed".to_string(),
        };

        let qual_status = match host.as_ref() {
            Some(h) => {
                let matching: Vec<_> = qual
                    .rows
                    .iter()
                    .filter(|row| {
                        row.recipe == r.name
                            && row.recipe_version == r.version
                            && row.platform == h.platform_id
                    })
                    .collect();
                if matching.is_empty() {
                    format!("unmeasured on {}", h.platform_id)
                } else if matching.iter().any(|row| {
                    matches!(
                        row.evaluate(),
                        devcroft::agent_qualification::RowVerdict::Qualified
                    )
                }) {
                    format!("qualified on {}", h.platform_id)
                } else {
                    let reasons = matching
                        .iter()
                        .filter_map(|row| match row.evaluate() {
                            devcroft::agent_qualification::RowVerdict::Qualified => None,
                            devcroft::agent_qualification::RowVerdict::Unqualified { reasons } => {
                                Some(
                                    reasons
                                        .iter()
                                        .map(ToString::to_string)
                                        .collect::<Vec<_>>()
                                        .join("; "),
                                )
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" | ");
                    format!("unqualified on {} ({reasons})", h.platform_id)
                }
            }
            None => "unknown platform".to_string(),
        };

        let resigned = r.resigned_platforms();
        let resigned_label = if resigned.is_empty() {
            String::new()
        } else {
            format!("  re-signed (ad-hoc) on {}", resigned.join(","))
        };
        println!(
            "{} {} [{}]  platforms={}  auth={}  acp={}  install={}  status={}{}",
            r.name,
            r.version,
            src_label,
            platforms.join(","),
            auth_modes.join(","),
            acp_label,
            install_state,
            qual_status,
            resigned_label
        );
    }

    // Also report any pinned objects not matching a loaded catalog entry.
    for pin in &pins {
        let in_catalog = catalog.recipes.iter().any(|r| {
            r.name == pin.recipe
                && r.version == pin.version
                && r.source.display_label() == pin.source
        });
        if !in_catalog {
            println!(
                "{} {} [{}]  install=pinned ({}, uncatalogued)",
                pin.recipe,
                pin.version,
                pin.source,
                &pin.object_id[..12.min(pin.object_id.len())]
            );
        }
    }
    0
}

fn parse_recipe_and_version(args: &[String], usage: &str) -> Result<(String, Option<String>), i32> {
    let mut recipe: Option<String> = None;
    let mut version: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("{usage}");
                    return Err(2);
                };
                if version.is_some() {
                    eprintln!("{usage}");
                    return Err(2);
                }
                version = Some(val.clone());
                i += 2;
            }
            flag if flag.starts_with('-') => {
                eprintln!("{usage}");
                return Err(2);
            }
            pos => {
                if recipe.is_some() {
                    eprintln!("{usage}");
                    return Err(2);
                }
                recipe = Some(pos.to_string());
                i += 1;
            }
        }
    }
    let Some(recipe) = recipe else {
        eprintln!("{usage}");
        return Err(2);
    };
    Ok((recipe, version))
}

fn cli_agent_install(args: &[String]) -> i32 {
    const USAGE: &str =
        "devcroft agent install: usage: devcroft agent install <recipe> [--version <v>]";
    let (recipe, version) = match parse_recipe_and_version(args, USAGE) {
        Ok(v) => v,
        Err(code) => return code,
    };
    match devcroft::agent_package::install(&recipe, version.as_deref(), None) {
        Ok(pin) => {
            println!(
                "installed {} {} [{}] object={}",
                pin.recipe, pin.version, pin.source, pin.object_id
            );
            // The object just published may be re-signed
            // (`add-agent-adhoc-resign` D6): say so, as `up` does.
            let platform = devcroft::agent_qualification::QualificationRecord::current_platform();
            if let Some(line) = devcroft::agent_package::Catalog::load()
                .ok()
                .and_then(|c| c.find(&pin.recipe, Some(&pin.version)).ok().cloned())
                .and_then(|r| r.resolve(platform, None).ok())
                .and_then(|r| r.resign_disclosure())
            {
                println!("devcroft: note: {line}");
            }
            0
        }
        Err(e) => {
            eprintln!("devcroft agent install: {e}");
            e.exit_code()
        }
    }
}

fn cli_agent_uninstall(args: &[String]) -> i32 {
    const USAGE: &str =
        "devcroft agent uninstall: usage: devcroft agent uninstall <recipe> [--version <v>]";
    let (recipe, version) = match parse_recipe_and_version(args, USAGE) {
        Ok(v) => v,
        Err(code) => return code,
    };
    match devcroft::agent_package::uninstall(&recipe, version.as_deref()) {
        Ok(removed) => {
            for pin in removed {
                println!(
                    "uninstalled {} {} [{}] object={}",
                    pin.recipe, pin.version, pin.source, pin.object_id
                );
            }
            0
        }
        Err(e) => {
            eprintln!("devcroft agent uninstall: {e}");
            e.exit_code()
        }
    }
}

/// `devcroft agent hook claude-code`: Claude Code's `PostToolUseFailure`
/// hook, run by the script `init --agent claude-code` writes
/// (`devcroft::agent_hook`). Silent, exit 0, for every failure the policy
/// did not cause. A failure of the hook itself exits 1, which Claude Code
/// shows the user rather than the model.
fn agent_hook(dir: &std::path::Path, args: &[String]) -> i32 {
    if args != ["claude-code"] {
        eprintln!(
            "devcroft agent: usage: devcroft agent hook claude-code (reads the hook's JSON on stdin)"
        );
        return 2;
    }
    let fail = |why: String| {
        eprintln!("devcroft agent hook: {why}");
        1
    };
    let mut input = String::new();
    if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input) {
        return fail(format!("reading stdin: {e}"));
    }
    let input: serde_json::Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(e) => return fail(format!("stdin is not the hook's JSON: {e}")),
    };
    let artifact = dir.join("policy.json");
    let artifact: devcroft::services::PolicyArtifact = match std::fs::read(&artifact)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
    {
        Ok(a) => a,
        Err(e) => return fail(format!("{}: {e}", artifact.display())),
    };
    // `<project>/.devcroft/<name>/`: the project is two levels up.
    let (Some(project_root), Ok(home), Ok(cwd)) = (
        dir.parent().and_then(|d| d.parent()),
        std::env::var("HOME"),
        std::env::current_dir(),
    ) else {
        return fail("cannot place this sandbox's project root, HOME or cwd".into());
    };
    // The tool's cwd, where the hook was given one.
    let cwd = input
        .get("cwd")
        .and_then(|c| c.as_str())
        .map(std::path::PathBuf::from)
        .unwrap_or(cwd);
    let sb = devcroft::agent_hook::Sandbox {
        policy: &artifact.policy,
        project_root,
        host_home: artifact.home.as_deref(),
        home: std::path::Path::new(&home),
        cwd: &cwd,
    };
    if let Some(out) = devcroft::agent_hook::claude_code(&sb, &input) {
        println!("{out}");
    }
    0
}

/// `30s`, `5m`, `2h`: how long before `now` `at` was.
fn ago(now: u64, at: u64) -> String {
    match now.saturating_sub(at) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

/// `fleet inspect`'s task and report lines: what devcroft observed, then,
/// separately, what the agent said. The agent's words are escaped.
#[cfg(target_os = "linux")]
fn print_task_and_report(
    a: &devcroft::fleet::supervisor::AgentStatus,
    state_dir: &std::path::Path,
) {
    use devcroft::fleet::report::escape;
    let now = devcroft::fleet::report::now_unix();
    if let Some(t) = &a.task {
        println!("task\t{}: {}", t.id, escape(&t.command.join(" ")));
        let mut state = t.outcome.to_string();
        match t.ended_unix {
            Some(end) => state.push_str(&format!(", after {}", ago(end, t.started_unix))),
            None => state.push_str(&format!(" for {}", ago(now, t.started_unix))),
        }
        if let Some(at) = a.last_output_unix {
            state.push_str(&format!(", last output {} ago", ago(now, at)));
        }
        println!("task state\t{state}");
        let dir = state_dir.join("agents").join(&a.record.id);
        println!(
            "task log\t{}",
            devcroft::fleet::task::log_path(&dir, &t.id).display()
        );
    }
    match &a.report {
        Ok(Some(r)) => {
            if let Some(n) = &r.attention {
                println!(
                    "attention\t{} (reported {} ago)",
                    escape(&n.message),
                    ago(now, n.at_unix)
                );
            }
            if let Some(n) = &r.progress {
                println!(
                    "progress\t{} (reported {} ago)",
                    escape(&n.message),
                    ago(now, n.at_unix)
                );
            }
            if let Some(c) = &r.claim {
                let message = c
                    .message
                    .as_deref()
                    .map(|m| format!(": {}", escape(m)))
                    .unwrap_or_default();
                println!(
                    "agent says\t{}{message} (reported {} ago; not what devcroft observed)",
                    c.outcome,
                    ago(now, c.at_unix)
                );
            }
        }
        Ok(None) => {}
        Err(why) => println!("report\tnot shown: {why}"),
    }
}

/// `Origin::Provider` takes `&'static str`; the manifest's provider name
/// is a runtime `String` by the time it reaches here, so this maps it
/// back to a static via `ProviderKind` (`up.rs`'s own attribution at
/// compile time uses the same method, for the same reason).
fn provider_static_name(name: &str) -> &'static str {
    devcroft::provider::ProviderKind::from_name(name)
        .map(devcroft::provider::ProviderKind::static_name)
        .unwrap_or("unknown")
}

/// `devcroft why --path <p> --op <read|write|readwrite> [name]`,
/// `devcroft why --host <domain> [name]`, `devcroft why --env <NAME> [--recorded] [name]`,
/// or `devcroft why --exec <CMD> [name]` (policy spec's "Explainable decisions"
/// requirement + `add-ux-diagnostics-phase2` D3).
fn cli_why(args: &[String]) -> i32 {
    const USAGE: &str = "devcroft why: usage: devcroft why [--vm] --path <p> --op <read|write|readwrite> [--provisioning] [name] | devcroft why [--vm] --host <domain> [--provisioning] [name] | devcroft why [--vm] --env <NAME> [name]";
    let mut provisioning = false;
    let mut vm_mode = false;
    let mut path: Option<String> = None;
    let mut op: Option<String> = None;
    let mut host: Option<String> = None;
    let mut env_name: Option<String> = None;
    let mut exec_cmd: Option<String> = None;
    let mut name_arg: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--vm" => vm_mode = true,
            "--path" => path = it.next().cloned(),
            "--op" => op = it.next().cloned(),
            "--host" => host = it.next().cloned(),
            "--env" => env_name = it.next().cloned(),
            "--exec" => exec_cmd = it.next().cloned(),
            "--recorded" => recorded = true,
            // The provider's activation script's context, not a session's.
            "--provisioning" => provisioning = true,
            flag if flag.starts_with('-') => {
                eprintln!("{USAGE}");
                return 2;
            }
            _ if name_arg.is_none() => name_arg = Some(a.clone()),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }

    if recorded && env_name.is_none() {
        eprintln!("devcroft why: config: --recorded is supported with --env <NAME> only");
        return 2;
    }
    if exec_cmd.is_some()
        && (path.is_some()
            || op.is_some()
            || host.is_some()
            || env_name.is_some()
            || provisioning
            || recorded)
    {
        eprintln!("{USAGE}");
        return 2;
    }
    if let Some(cmd) = exec_cmd.as_deref()
        && cmd.trim().is_empty()
    {
        eprintln!("devcroft why: config: --exec requires a non-empty command or path");
        return 2;
    }

    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("devcroft why: cannot determine current directory: {e}");
            return 1;
        }
    };
    // Inside a sandbox, answer from the recorded effective policy artifact —
    // never open `devcroft.toml`, which is masked/denied (`add-manifest-approval` D9).
    if let Some(dir) = own_sandbox_dir() {
        let artifact_path = dir.join("policy.json");
        let artifact: devcroft::services::PolicyArtifact = match std::fs::read(&artifact_path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(p) => p,
            Err(e) => {
                println!("UNKNOWN");
                println!(
                    "inside sandbox, its policy record {} gave: {e}",
                    artifact_path.display()
                );
                return 1;
            }
        };
        if provisioning && env_name.is_some() {
            eprintln!(
                "devcroft why: --env answers for sessions only; the activation script starts \
                 from the same environment"
            );
            return 2;
        }
        if let Some(name) = env_name {
            return print_recorded_env_from_artifact(&name, &artifact.policy);
        }
        if let Some(cmd) = exec_cmd {
            let root = dir.parent().and_then(|d| d.parent());
            return print_exec_provenance(
                &cmd,
                None,
                &artifact.policy,
                root,
                artifact.home.as_deref(),
            );
        }
        if let Some(host) = host {
            let (runtime, during) = devcroft::policy::why_host_in_contexts(
                &artifact.policy,
                &artifact.policy.provisioning_network_allow,
                &host,
            );
            let (asked, other) = if provisioning {
                (&during, &runtime)
            } else {
                (&runtime, &during)
            };
            print_explanation(asked);
            if asked.allowed != other.allowed {
                let verdict = if other.allowed { "ALLOWED" } else { "DENIED" };
                let why = match (provisioning, other.allowed) {
                    (true, true) => {
                        "provisioning inherits nothing from [network] allow; if the activation \
                         script needs it, declare it in [provisioning.network] allow"
                    }
                    (true, false) => "sessions never get the provisioning allowlist",
                    (false, true) => "the provider's activation script only, never a session",
                    (false, false) => {
                        "the activation script inherits nothing from [network] allow; if it needs \
                         this, declare it in [provisioning.network] allow"
                    }
                };
                let context = if provisioning {
                    "at runtime"
                } else {
                    "during provisioning"
                };
                println!("{context}: {verdict} ({}); {why}", other.detail);
            }
            return 0;
        }
        if let (Some(p), Some(op_str)) = (path, op) {
            let op = match op_str.as_str() {
                "read" => devcroft::policy::Op::Read,
                "write" => devcroft::policy::Op::Write,
                "readwrite" => devcroft::policy::Op::ReadWrite,
                other => {
                    eprintln!(
                        "devcroft why: unknown --op {other:?} (expected read, write, or readwrite)"
                    );
                    return 2;
                }
            };
            let explanation = if std::path::Path::new(&p).is_absolute()
                && let Some(root) = dir.parent().and_then(|d| d.parent())
            {
                devcroft::policy::why_resolved(
                    &artifact.policy,
                    std::path::Path::new(&p),
                    root,
                    artifact.home.as_deref(),
                    op,
                )
            } else {
                devcroft::policy::why_path(&artifact.policy, &normalize_path_for_policy(&p), op)
            };
            print_explanation(&explanation);
            if provisioning {
                println!(
                    "provisioning has the same filesystem as runtime, so this is its answer too"
                );
            }
            return 0;
        }
        eprintln!("{USAGE}");
        return 2;
    }
    let (manifest, project_root) =
        match resolve_manifest_strict_with_root(name_arg.as_deref(), &cwd, "why") {
            Ok(v) => v,
            Err(code) => return code,
        };
    if vm_mode
        || devcroft::vm::load_vm_instance(&manifest.sandbox.name)
            .ok()
            .flatten()
            .is_some()
    {
        if provisioning && env_name.is_some() {
            eprintln!(
                "devcroft why: --env answers for sessions only; the activation script starts from the same environment"
            );
            return 2;
        }
        let user_config = match devcroft::config::load_user_config() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("devcroft why: {e}");
                return 2;
            }
        };
        let access = match vm_user_access(&project_root, user_config, false) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("devcroft why: {e}");
                return 2;
            }
        };
        let plan = match devcroft::vm::plan_vm_authority(
            &project_root,
            &manifest.network.allow,
            &manifest.env.forward,
            &access.credentials,
            devcroft::vm::DEFAULT_VM_VCPUS,
            devcroft::vm::DEFAULT_VM_MEMORY_MIB,
        ) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("devcroft why: {e}");
                return e.exit_code();
            }
        };
        if let Some(host_val) = host {
            let v = devcroft::vm::explain_vm_why_host(
                manifest.network.default == devcroft::config::NetworkDefault::Allow,
                &plan,
                &manifest.network.allow,
                &access.brokers,
                &host_val,
                provisioning,
            );
            println!("{}", if v.allowed { "ALLOWED" } else { "DENIED" });
            println!("{}", v.detail);
            return 0;
        }
        if let Some(name_val) = env_name {
            if access
                .withheld
                .iter()
                .any(|w| w.contains(&format!("`{name_val}`")))
            {
                println!("DENIED");
                println!(
                    "withheld: your `{name_val}` credential is delivered only to a checkout you approved with `devcroft trust`"
                );
                return 0;
            }
            let v = devcroft::vm::explain_vm_why_env(
                &plan,
                &manifest.env.vars,
                &access.brokers,
                &access.credentials,
                &name_val,
            );
            println!("{}", if v.allowed { "ALLOWED" } else { "DENIED" });
            println!("{}", v.detail);
            return 0;
        }
        let (Some(path_val), Some(op_val)) = (path, op) else {
            eprintln!("{USAGE}");
            return 2;
        };
        if !matches!(op_val.as_str(), "read" | "write" | "readwrite") {
            eprintln!("devcroft why: --op must be read, write, or readwrite");
            return 2;
        }
        let shares = devcroft::vm::expected_share_paths(&manifest.sandbox.name, &project_root);
        let protect = match devcroft::vm::expected_protections(
            &manifest.sandbox.name,
            &project_root,
            access.trusted_manifest_sha256.is_some(),
        ) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("devcroft why: {e}");
                return e.exit_code();
            }
        };
        let v = devcroft::vm::explain_vm_why_path(&shares, &protect, &path_val, &op_val);
        println!("{}", if v.allowed { "ALLOWED" } else { "DENIED" });
        println!("{}", v.detail);
        return 0;
    }
    let (compiled, fidelity) = compile_with_provider_grants(&manifest, &project_root);
    // An inverted verdict is worse than none: an agent acts on it. So an
    // incomplete policy gives no bare ALLOWED/DENIED, only why it cannot.
    if let Some(why) = fidelity.incomplete() {
        println!("UNKNOWN");
        println!("{why}");
        return 1;
    }
    if !fidelity.is_verified_artifact() {
        if let Err(e) = devcroft::policy::check_project_root_against_baseline_denials(&project_root)
        {
            eprintln!("devcroft why: config: {e}");
            return 2;
        }
        if let Err(overlap) = compiled.check_effective_grants(&project_root) {
            let (layer, code) = match overlap.layer() {
                devcroft::policy::OverlapLayer::Config => ("config", 2),
                devcroft::policy::OverlapLayer::Provider => ("provider", 3),
                devcroft::policy::OverlapLayer::Backend => ("backend", 4),
            };
            eprintln!("devcroft why: {layer}: {overlap}");
            return code;
        }
    }

    if let Some(host) = host {
        // Both contexts, so an answer for one names the other when they
        // differ: a host a session reaches and the script does not (or the
        // reverse) is the confusion the split creates.
        let (runtime, during) = devcroft::policy::why_host_in_contexts(
            &compiled,
            &compiled.provisioning_network_allow,
            &host,
        );
        let (asked, other) = if provisioning {
            (&during, &runtime)
        } else {
            (&runtime, &during)
        };
        print_explanation(asked);
        if asked.allowed != other.allowed {
            let verdict = if other.allowed { "ALLOWED" } else { "DENIED" };
            // Why the two differ depends on which one allows it.
            let why = match (provisioning, other.allowed) {
                (true, true) => {
                    "provisioning inherits nothing from [network] allow; if the activation \
                     script needs it, declare it in [provisioning.network] allow"
                }
                (true, false) => "sessions never get the provisioning allowlist",
                (false, true) => "the provider's activation script only, never a session",
                (false, false) => {
                    "the activation script inherits nothing from [network] allow; if it needs \
                     this, declare it in [provisioning.network] allow"
                }
            };
            let context = if provisioning {
                "at runtime"
            } else {
                "during provisioning"
            };
            println!("{context}: {verdict} ({}); {why}", other.detail);
        }
        return 0;
    }

    // `own-sandbox-environment`: the failure this change introduces is a tool
    // that worked yesterday not finding a variable — surfacing *inside* the
    // sandbox, far from its cause. `why` is where that question gets asked,
    // because it is the same shape as the ones already answered here and it is
    // reached at the moment of confusion rather than in output nobody reads.
    //
    // Answerable without resolving the provider, which matters: resolution is
    // slow and needs a working environment, and a user debugging a missing
    // variable may have neither.
    if let Some(name) = env_name {
        // The user's own request, which the manifest cannot show.
        let requested = devcroft::config::load_user_config()
            .map(|c| c.credentials.contains(&name))
            .unwrap_or(false);
        if requested && !manifest.env.vars.contains_key(&name) {
            if std::env::var_os(&name).is_some() {
                println!("PRESENT");
                println!(
                    "forwarded from your shell by `[credentials] env` in your user \
                     configuration; every process in the sandbox can read it"
                );
            } else {
                println!("ABSENT");
                println!(
                    "your `[credentials] env` asks for it, but it is not set in this shell — \
                     `up` refuses until it is"
                );
            }
            return 0;
        }
        let declared_forward = manifest.env.forward.contains(&name);
        let declared_literal = manifest.env.vars.get(&name);
        let on_host = std::env::var(&name).ok();
        match (declared_forward, declared_literal, &on_host) {
            (true, _, Some(_)) => {
                println!("PRESENT");
                println!("forwarded from your shell by `[env] forward`");
            }
            (true, _, None) => {
                println!("ABSENT");
                println!(
                    "`[env] forward` asks for it, but it is not set in this shell — \
                     `up` warns and continues"
                );
            }
            (false, Some(value), _) => {
                println!("PRESENT");
                println!("set by `[env.vars]` to {value:?}");
            }
            // The case this exists for.
            (false, None, Some(_)) => {
                println!("ABSENT");
                println!(
                    "it is set in your shell and the sandbox does not inherit your shell\n  \
                     add it: [env] forward = [\"{name}\"]"
                );
            }
            (false, None, None) => {
                println!("UNKNOWN");
                println!(
                    "not set in this shell and not declared in the manifest; if the sandbox \
                     has it, it came from the provider's activation"
                );
            }
        }
        return 0;
    }

    let (Some(path), Some(op)) = (path, op) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let op = match op.as_str() {
        "read" => devcroft::policy::Op::Read,
        "write" => devcroft::policy::Op::Write,
        "readwrite" => devcroft::policy::Op::ReadWrite,
        _ => {
            eprintln!("devcroft why: --op must be read, write, or readwrite");
            return 2;
        }
    };
    // An absolute path is judged as the backend judges it, against resolved
    // rules: compared to their written forms, every absolute path inside the
    // project came back DENIED. Inside a sandbox `.` is two levels above
    // its own directory, and `~` the host's home its artifact records,
    // never the sandbox's `HOME`.
    let resolved_against = if std::path::Path::new(&path).is_absolute() {
        match &fidelity {
            Fidelity::FromArtifact(artifact) => own_sandbox_dir()
                .and_then(|d| Some(d.parent()?.parent()?.to_path_buf()))
                .map(|root| {
                    let home = std::fs::read(artifact)
                        .ok()
                        .and_then(|b| {
                            serde_json::from_slice::<devcroft::services::PolicyArtifact>(&b).ok()
                        })
                        .and_then(|a| a.home);
                    (root, home)
                }),
            _ => Some((
                project_root.clone(),
                std::env::var_os("HOME").map(Into::into),
            )),
        }
    } else {
        None
    };
    let explanation = match resolved_against {
        Some((root, home)) => devcroft::policy::why_resolved(
            &compiled,
            std::path::Path::new(&path),
            &root,
            home.as_deref(),
            op,
        ),
        None => devcroft::policy::why_path(&compiled, &normalize_path_for_policy(&path), op),
    };
    print_explanation(&explanation);
    if provisioning {
        // The same rules: provisioning has the runtime's filesystem.
        println!("provisioning has the same filesystem as runtime, so this is its answer too");
    }
    0
}

fn print_explanation(e: &devcroft::policy::Explanation) {
    println!("{}", if e.allowed { "ALLOWED" } else { "DENIED" });
    println!("{}", e.detail);
}

/// `devcroft why --env <NAME> --recorded` (`add-ux-diagnostics-phase2` D3):
/// reports recorded generation origins by variable name only — never values.
fn print_recorded_env_explanation(
    sandbox_name: &str,
    var: &str,
    meta: Option<&devcroft::lifecycle::Meta>,
    compiled: &devcroft::policy::CompiledPolicy,
) -> i32 {
    let Some(meta) = meta else {
        println!("UNKNOWN");
        println!(
            "sandbox '{sandbox_name}' has no recorded generation yet; run `devcroft up` first"
        );
        return 1;
    };

    if meta.credentials.iter().any(|c| c == var) {
        println!("PRESENT (recorded)");
        println!("origin: [credentials] env (forwarded from host shell at `up`; value omitted)");
        return 0;
    }
    if let Some(b) = meta.brokers.iter().find(|b| b.env == var) {
        println!("PRESENT (recorded)");
        println!(
            "origin: [[credentials.broker]] for host `{}` (sandbox holds placeholder; proxy injects real value; value omitted)",
            b.host
        );
        return 0;
    }
    if let Some(b) = meta.brokers.iter().find(|b| b.endpoint_env == var) {
        println!("PRESENT (recorded)");
        println!(
            "origin: [[credentials.broker]] endpoint for host `{}` (value omitted)",
            b.host
        );
        return 0;
    }
    if let Some(a) = meta.allocations.iter().find(|a| a.var == var) {
        println!("PRESENT (recorded)");
        println!(
            "origin: network.services.{} port allocation (value omitted)",
            a.service
        );
        return 0;
    }
    if meta.agent_stripped_runtime_env.iter().any(|v| v == var) {
        println!("STRIPPED (recorded)");
        println!("origin: [agent] strip_runtime_env (stripped on agent launches)");
        return 0;
    }
    if let Some(entry) = compiled.agent_launch_env.iter().find(|e| {
        e.value == var
            || e.value
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == var)
    }) {
        println!("PRESENT (recorded)");
        println!("origin: agent.launch_env ({}; value omitted)", entry.origin);
        return 0;
    }
    if let Some(na) = meta.not_applied.iter().find(|na| {
        na.key == "env.vars" || na.key == "env.forward" || na.key == format!("env.vars.{var}")
    }) {
        println!("NOT APPLIED (recorded)");
        println!(
            "origin: untrusted manifest admission ({}: {})",
            na.key, na.summary
        );
        return 0;
    }
    if meta.session_locale.is_some() && matches!(var, "LANG" | "LC_ALL" | "LC_CTYPE") {
        println!("PRESENT (recorded)");
        println!("origin: session locale resolution (value omitted)");
        return 0;
    }

    println!("UNKNOWN (recorded)");
    println!(
        "not in recorded overlay tables (credentials, brokers, allocations, agent.launch_env, \
         not_applied, session_locale); if present in sessions, it came from provider capture \
         or `[env.vars]`/`[env] forward` (values are not stored in Meta)"
    );
    0
}

fn print_recorded_env_from_artifact(var: &str, compiled: &devcroft::policy::CompiledPolicy) -> i32 {
    if let Some(entry) = compiled.credentials_broker.iter().find(|e| {
        e.value
            .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
            .any(|tok| tok == var)
    }) {
        println!("PRESENT (recorded)");
        println!(
            "origin: credentials.broker ({}; value omitted)",
            entry.origin
        );
        return 0;
    }
    if let Some((svc, _, _)) = compiled.allocations.iter().find(|(_, v, _)| v == var) {
        println!("PRESENT (recorded)");
        println!("origin: network.services.{svc} port allocation (value omitted)");
        return 0;
    }
    if let Some(entry) = compiled.agent_launch_env.iter().find(|e| {
        e.value == var
            || e.value
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == var)
    }) {
        println!("PRESENT (recorded)");
        println!("origin: agent.launch_env ({}; value omitted)", entry.origin);
        return 0;
    }
    if let Some(na) = compiled.not_applied.iter().find(|na| {
        na.key == "env.vars" || na.key == "env.forward" || na.key == format!("env.vars.{var}")
    }) {
        println!("NOT APPLIED (recorded)");
        println!(
            "origin: untrusted manifest admission ({}: {})",
            na.key, na.summary
        );
        return 0;
    }
    println!("UNKNOWN (recorded)");
    println!(
        "not in this sandbox's recorded policy artifact; values are never printed by `--recorded`"
    );
    0
}

/// `devcroft why --exec <CMD>` (`add-ux-diagnostics-phase2` D3): explains
/// calculated provenance for known base-runtime utilities and absolute paths,
/// always stating that arbitrary exec also depends on cwd, per-session PATH,
/// and overlays.
fn print_exec_provenance(
    cmd: &str,
    meta: Option<&devcroft::lifecycle::Meta>,
    compiled: &devcroft::policy::CompiledPolicy,
    project_root: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> i32 {
    const CAVEAT: &str = "note: reflects recorded provenance and compiled policy; actual \
                          execution also depends on cwd, per-session PATH, file mode, \
                          dynamic loader, and overlays";

    let base_runtime = meta.and_then(|m| m.base_runtime.as_ref());

    if cmd.starts_with('/') {
        if let Some(record) = base_runtime
            && let Some(entry) = record.entries.iter().find(|e| e.lookup == cmd)
        {
            if entry.provenance.kind() == "absent" {
                println!("ABSENT");
            } else {
                println!("RESOLVED");
            }
            println!("recorded lookup `{cmd}`: {}", entry.provenance);
            println!("{CAVEAT}");
            return 0;
        }
        let explanation = match project_root {
            Some(root) => devcroft::policy::why_resolved(
                compiled,
                std::path::Path::new(cmd),
                root,
                home,
                devcroft::policy::Op::Read,
            ),
            None => devcroft::policy::why_path(
                compiled,
                &normalize_path_for_policy(cmd),
                devcroft::policy::Op::Read,
            ),
        };
        if !explanation.allowed {
            println!("DENIED");
            println!(
                "compiled policy refuses reading `{cmd}`: {}",
                explanation.detail
            );
        } else {
            println!("UNKNOWN");
            println!(
                "`{cmd}` is readable under compiled policy ({}), not listed in recorded base_runtime",
                explanation.detail
            );
        }
        println!("{CAVEAT}");
        return 0;
    }

    if cmd.contains('/') {
        println!("UNKNOWN");
        println!(
            "relative path `{cmd}` cannot be resolved statically because it depends on the session's working directory"
        );
        println!("{CAVEAT}");
        return 0;
    }

    if let Some(record) = base_runtime
        && let Some(entry) = record
            .entries
            .iter()
            .find(|e| e.name == cmd && e.lookup == devcroft::runtime::provenance::BY_NAME)
    {
        if entry.provenance.kind() == "absent" {
            println!("ABSENT");
        } else {
            println!("RESOLVED");
        }
        println!("recorded PATH lookup for `{cmd}`: {}", entry.provenance);
        for abs in record
            .entries
            .iter()
            .filter(|e| e.name == cmd && e.lookup != devcroft::runtime::provenance::BY_NAME)
        {
            println!("  also recorded `{}`: {}", abs.lookup, abs.provenance);
        }
        println!("{CAVEAT}");
        return 0;
    }

    if cmd == "sh"
        && let Some(shell) = meta.and_then(|m| m.shell.as_deref())
    {
        println!("RESOLVED");
        println!("recorded sandbox shell: {shell}");
        println!("{CAVEAT}");
        return 0;
    }
    if cmd == "bash"
        && let Some(bash) = meta.and_then(|m| m.agent_shell.as_deref())
    {
        println!("RESOLVED");
        println!("recorded agent bash: {bash}");
        println!("{CAVEAT}");
        return 0;
    }

    println!("UNKNOWN");
    if meta.is_none() {
        println!(
            "no recorded generation found; run `devcroft up` to record base-runtime provenance"
        );
    } else {
        println!(
            "`{cmd}` is not in the recorded base-runtime table; if available, it comes from the \
             provider's PATH or tooling layer"
        );
    }
    println!("{CAVEAT}");
    0
}

/// Rewrites an absolute path under `$HOME` back to devcroft's own `~/...`
/// shorthand before it reaches `why_path`. Policy rules (baseline
/// credential paths, `filesystem.*` grants) are stored and compared in
/// that shorthand (`paths::is_within` treats `~/...` and `/...` as
/// disjoint root namespaces on purpose, so unrelated absolute and
/// home-relative grants can never accidentally alias) — but a real shell
/// expands `~` in `--path ~/.aws/credentials` *before* devcroft ever sees
/// the argument, so without this, every credential-path `why` query would
/// report "no matching devcroft rule" instead of the real `baseline`
/// origin, even though the underlying `nono why` verdict is still
/// correct.
fn normalize_path_for_policy(path: &str) -> String {
    let Ok(home) = std::env::var("HOME") else {
        return path.to_string();
    };
    if path == home {
        return "~".to_string();
    }
    // The extra `/` check matters: `/home/vscode2` is not under
    // `/home/vscode` just because it shares a string prefix with it.
    match path
        .strip_prefix(&home)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        Some(rest) => format!("~/{rest}"),
        None => path.to_string(),
    }
}

/// Shared by `down`/`rm`: an explicit name (first positional arg) or the
/// one `resolve_sandbox_name` finds from cwd. `usage`/`cmd` are baked in
/// by each caller so the usage/error text stays command-specific.
fn resolve_name_arg(args: &[String], usage: &str, cmd: &str) -> Result<String, i32> {
    if args.len() > 1 {
        eprintln!("{usage}");
        return Err(2);
    }
    match args.first() {
        // A bare "--foo" is never a valid sandbox name (config::is_valid_name
        // requires starting with [a-z0-9]); treated as one anyway, this
        // silently swallowed unrecognized/misplaced flags as the positional
        // name instead of rejecting them — e.g. `down --yes` (down has no
        // such flag; only `rm`/`up --recreate` do) reported "sandbox
        // '--yes' is down" rather than a usage error.
        Some(name) if name.starts_with("--") => {
            eprintln!("{usage}");
            Err(2)
        }
        // config spec's "Name constraints" requirement, extended to any
        // source of a sandbox name (not just `[sandbox].name`): this
        // string becomes a `StatePaths` component unchanged, so a value
        // like `../../target` reaches `remove_dir_all` on `rm` untouched
        // — found by adversarial review, confirmed live by actually
        // deleting a scratch directory outside the state root with it.
        // Rejected here, before `StatePaths::new` is ever called, rather
        // than only inside it: this is the layer that can report exit 2
        // and name the value, which a bare `io::Error` from deep inside
        // `StatePaths::new` cannot without every caller's own error type
        // learning to distinguish it from an ordinary I/O failure.
        Some(name) if !devcroft::config::is_valid_name(name) => {
            eprintln!(
                "devcroft {cmd}: '{name}' is not a valid sandbox name \
                 ([a-z0-9][a-z0-9-]{{0,31}}); did you mean '{}'?",
                devcroft::config::slugify(name)
            );
            Err(2)
        }
        Some(name) => Ok(name.clone()),
        None => {
            let cwd = std::env::current_dir().map_err(|e| {
                eprintln!("devcroft {cmd}: cannot determine current directory: {e}");
                1
            })?;
            resolve_sandbox_name(&cwd).map_err(|msg| {
                eprintln!("devcroft {cmd}: {msg}");
                2
            })
        }
    }
}

/// Ancestor-walks from `start` for `devcroft.toml` (config::discover),
/// parses it, and returns it alongside its project root (the manifest's
/// parent dir) — the cli spec's "Name resolution" requirement's second
/// tier ("the sandbox whose project root contains the cwd") for every
/// command that needs the full manifest (`up`, `status`, `policy`, `why`),
/// not just the name (`exec`/`shell`/`down`/`rm`/`ps`, which only need
/// `resolve_sandbox_name` below).
fn discover_manifest(
    start: &std::path::Path,
) -> Result<(devcroft::config::Manifest, std::path::PathBuf), String> {
    discover_manifest_with_warnings(start).map(|(manifest, root, _)| (manifest, root))
}

/// As [`discover_manifest`], but also hands back the validation warnings
/// `config::parse` produced.
///
/// Split out rather than folded into every caller because the `config`
/// spec scopes these precisely: a sensitive-path grant "prints a warning
/// at `up`, once", not on every command that happens to read the
/// manifest. `up` is the one caller that asks for them; `status`,
/// `policy`, and `why` deliberately do not, so re-running them does not
/// re-nag about a grant the user has already been told about.
///
/// They used to be dropped at *every* call site, `up` included, so the
/// spec's two warning scenarios could not fire at all — found by
/// adversarial review, not by a failing test, because nothing tested
/// them.
fn discover_manifest_with_warnings(
    start: &std::path::Path,
) -> Result<
    (
        devcroft::config::Manifest,
        std::path::PathBuf,
        Vec<devcroft::config::Warning>,
    ),
    String,
> {
    let manifest_path = devcroft::config::discover(start).map_err(|_| {
        format!(
            "no devcroft.toml found in this directory or its ancestors; pass a sandbox name explicitly.{}",
            known_sandboxes_suffix()
        )
    })?;
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("reading {}: {e}", manifest_path.display()))?;
    let (manifest, warnings) =
        devcroft::config::parse(&text).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let project_root = manifest_path.parent().unwrap_or(start).to_path_buf();
    Ok((manifest, project_root, warnings))
}

/// The cli spec's "Name resolution": "otherwise fail with exit code 2
/// listing known sandboxes" — appended to `discover_manifest`'s
/// not-found error. Empty (no suffix at all) when `ps` itself fails or
/// there's nothing to list, rather than compounding one error with
/// another.
fn known_sandboxes_suffix() -> String {
    match devcroft::lifecycle::ps() {
        Ok(sandboxes) if !sandboxes.is_empty() => {
            let names: Vec<&str> = sandboxes.iter().map(|s| s.name.as_str()).collect();
            format!(" Known sandboxes: {}.", names.join(", "))
        }
        _ => String::new(),
    }
}

/// The minimum `exec`/`shell`/`down`/`rm`/`logs` need to resolve an
/// implicit name: just `[sandbox].name`, validated as a slug, without
/// parsing the rest of `devcroft.toml` (`remove-manifest-filesystem` D6).
fn resolve_sandbox_name(start: &std::path::Path) -> Result<String, String> {
    match devcroft::config::load_sandbox_name(start) {
        Ok((name, _)) => Ok(name),
        Err(devcroft::config::ConfigError::NotFound) => Err(format!(
            "no devcroft.toml found in this directory or its ancestors; pass a sandbox name explicitly.{}",
            known_sandboxes_suffix()
        )),
        Err(e) => Err(format!("config: {e}")),
    }
}

/// For commands that need the *full* manifest (`up`, `status`, `policy`,
/// `why`): resolves it from `cwd`, and — if an explicit `name` was also
/// given — confirms the discovered manifest actually matches it, since a
/// name that happens to resolve to some *other* project's devcroft.toml
/// is a `discover_manifest` false friend, not a fresh lookup.
fn resolve_manifest_strict_with_root(
    name_arg: Option<&str>,
    cwd: &std::path::Path,
    cmd: &str,
) -> Result<(devcroft::config::Manifest, std::path::PathBuf), i32> {
    match discover_manifest(cwd) {
        Ok((manifest, project_root)) => {
            // A sandbox brought up here under another name (`up --name`,
            // how two worktrees or two sandboxes of one project get
            // distinct identities) is this project's too: its recorded
            // state names this project root. It is resolved with the name
            // overridden, as `up --name` applied it. Without this, `status`
            // could not report such a sandbox's allocated ports at all.
            if let Some(name) = name_arg
                && manifest.sandbox.name != name
                && recorded_for_this_project(name, &project_root)
            {
                return Ok((
                    devcroft::config::Manifest {
                        sandbox: devcroft::config::Sandbox {
                            name: name.to_string(),
                        },
                        ..manifest
                    },
                    project_root,
                ));
            }
            if let Some(name) = name_arg
                && manifest.sandbox.name != name
            {
                eprintln!(
                    "devcroft {cmd}: the manifest discovered from this directory is for sandbox '{}', not '{name}'; run from within {name}'s own project directory",
                    manifest.sandbox.name
                );
                return Err(2);
            }
            Ok((manifest, project_root))
        }
        Err(msg) => {
            eprintln!("devcroft {cmd}: config: {msg}");
            Err(2)
        }
    }
}

/// For a healthy sandbox (`up` returning `AlreadyUp`, or `status` with a
/// live keeper), warn if the running generation's verified policy artifact
/// still carries rules from the removed `[filesystem]` section, or if that
/// artifact cannot be verified (`remove-manifest-filesystem` D7).
fn print_legacy_filesystem_notice(sandbox_name: &str, project_root: &std::path::Path) {
    let meta = devcroft::lifecycle::StatePaths::new(sandbox_name)
        .ok()
        .and_then(|paths| devcroft::lifecycle::read_meta(&paths.meta).ok().flatten());
    let root = meta
        .as_ref()
        .map(|m| std::path::Path::new(&m.project_root))
        .unwrap_or(project_root);
    let artifact = devcroft::services::policy_artifact(root, sandbox_name);
    if let Some(meta) = meta
        && let Some(digest) = &meta.policy_digest
        && let Ok(bytes) = std::fs::read(&artifact)
        && devcroft::lifecycle::policy_digest(&bytes) == *digest
        && let Ok(policy) = serde_json::from_slice::<devcroft::policy::CompiledPolicy>(&bytes)
    {
        let has_legacy_filesystem = policy
            .filesystem_allow
            .iter()
            .chain(&policy.filesystem_read)
            .chain(&policy.filesystem_deny)
            .any(|rule| {
                matches!(
                    rule.origin,
                    devcroft::policy::Origin::Manifest(key) if key.starts_with("filesystem")
                )
            });
        if has_legacy_filesystem {
            println!(
                "devcroft: warning: running generation still carries rules from the removed `[filesystem]` section; run `devcroft up --recreate` to apply the current manifest."
            );
        }
    } else {
        println!(
            "devcroft: warning: cannot confirm whether the running generation still carries rules from the removed `[filesystem]` section (could not verify {}); run `devcroft up --recreate` to apply the current manifest.",
            artifact.display()
        );
    }
}

/// Whether sandbox `name`'s recorded state was created from `project_root`.
fn recorded_for_this_project(name: &str, project_root: &std::path::Path) -> bool {
    let Ok(paths) = devcroft::lifecycle::StatePaths::new(name) else {
        return false;
    };
    let Ok(Some(meta)) = devcroft::lifecycle::read_meta(&paths.meta) else {
        return false;
    };
    let canonical = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    canonical(std::path::Path::new(&meta.project_root)) == canonical(project_root)
}

/// Prints the manifest's validation warnings, one per line, on stderr.
///
/// Best-effort by design: the manifest has already been discovered and
/// parsed successfully by the caller at this point, so a failure to
/// re-read it here is not worth failing `up` over — the warnings are
/// advisory, and losing them is strictly better than refusing to bring
/// up a valid sandbox because a second read raced.
///
/// stderr rather than stdout so `up`'s own machine-readable-ish progress
/// lines stay unpolluted, matching how every other advisory in this
/// binary is emitted.
fn print_manifest_warnings(cwd: &std::path::Path) {
    let Ok((_, _, warnings)) = discover_manifest_with_warnings(cwd) else {
        return;
    };
    for warning in warnings {
        eprintln!("devcroft: warning: {warning}");
    }
}

/// The policy spec's "Degraded capability surfacing" requirement: report
/// aspects this host's backend cannot enforce, "once at `up` with
/// severity `warning`, never silently dropping them" — CLAUDE.md's
/// "Degraded capabilities are surfaced, never silent" invariant.
///
/// This was specified from the MVP and never wired into `up`:
/// `detect_degraded` had exactly one caller, `doctor`. On Linux that was
/// latent — nothing is degraded here, so the missing call printed
/// nothing and the absence looked identical to correctness. On macOS,
/// where domain filtering is the aspect that degrades, `up` would have
/// dropped the warning entirely, which is the precise failure the
/// requirement exists to prevent. Found by an adversarial review of
/// `add-egress-proxy`, whose own spec restates the same obligation
/// ("named at `up` and in `doctor`").
///
/// Takes the already-resolved `Manifest` rather than re-discovering from
/// cwd like `print_manifest_warnings` does: the caller has one in hand,
/// and re-reading would let the two warning sets disagree about which
/// manifest they describe.
fn print_degraded_capabilities(manifest: &devcroft::config::Manifest) {
    let compiled = devcroft::policy::compile(manifest);
    for degraded in devcroft::policy::detect_degraded(&compiled) {
        eprintln!("devcroft: warning: {degraded}");
    }
}

/// The cli spec's "Non-interactive safety": never prompt (or require an
/// interactive prompt) when stdout isn't a tty.
fn stdout_is_tty() -> bool {
    unsafe { libc::isatty(libc::STDOUT_FILENO) != 0 }
}

/// The error contract's exit code for an `up` failure, shared by explicit
/// `up` and auto-up (`validate-before-recreate`): 1 state, 2 config or
/// policy, 3 provider, 4 backend, 5 keeper or ssh.
fn up_error_code(e: &devcroft::lifecycle::UpError) -> i32 {
    use devcroft::lifecycle::UpError;
    match e {
        UpError::State(_) => 1,
        UpError::Policy(_) | UpError::Config(_) => 2,
        UpError::Provider(_) => 3,
        UpError::Backend(_) => 4,
        UpError::Keeper(_) | UpError::Ssh(_) => 5,
    }
}

/// Auto-up convenience (exec spec, task 5.3): if `sandbox_name` isn't
/// healthy, brings it up before the caller proceeds, printing a line
/// first so its output precedes whatever `exec`/`shell` streams next
/// (spec scenario: "the `up` output preceding the prompt"). Silent, and
/// `Ok`, when the sandbox is already healthy *or* no manifest matching
/// `sandbox_name` can be discovered from `cwd` — the latter just leaves
/// `exec`/`shell` to fail with their own "not running" error afterward,
/// same as before this existed. Only an attempted-and-failed `up` is
/// reported as an error here.
///
/// It starts a down sandbox with the same user configuration as explicit
/// `up` (credentials, brokers, tooling layer), and its error carries the
/// error contract's exit code rather than a fixed one
/// (`validate-before-recreate`).
/// The user configuration's credentials as a VM of this checkout may receive
/// them: all of them when `devcroft trust` approved this manifest, none
/// otherwise, as native `up` withholds them (`add-manifest-approval` D7).
struct VmUserAccess {
    brokers: Vec<devcroft::config::BrokerDecl>,
    credentials: Vec<String>,
    /// One line for each credential withheld.
    withheld: Vec<String>,
    trusted_manifest_sha256: Option<String>,
    just_invalidated: bool,
    /// The manifest whose bytes were admitted.
    manifest: devcroft::config::Manifest,
}

/// Admit the checkout for VM mode. `for_up` records an approval that the
/// current bytes no longer match as invalidated; describing commands don't.
fn vm_user_access(
    project_root: &std::path::Path,
    user_config: devcroft::config::UserConfig,
    for_up: bool,
) -> Result<VmUserAccess, String> {
    let loaded = devcroft::config::load_verified_at(project_root).map_err(|e| e.to_string())?;
    let netns = devcroft::trust::default_has_own_netns();
    let admitted = if for_up {
        devcroft::trust::admit_for_up(&loaded, netns)
    } else {
        devcroft::trust::admit_read_only(&loaded, netns)
    }
    .map_err(|e| format!("config: trust admission: {e}"))?;
    let trusted = admitted.trust_state == devcroft::trust::TrustState::Trusted;
    let (brokers, credentials, withheld) = if trusted {
        (user_config.brokers, user_config.credentials, Vec::new())
    } else {
        let credentials = user_config
            .credentials
            .iter()
            .map(|name| format!("user credential `{name}`"));
        let brokers = user_config
            .brokers
            .iter()
            .map(|b| format!("user broker `{}` ({})", b.env, b.host));
        (Vec::new(), Vec::new(), credentials.chain(brokers).collect())
    };
    Ok(VmUserAccess {
        brokers,
        credentials,
        withheld,
        trusted_manifest_sha256: trusted.then(|| loaded.sha256.clone()),
        just_invalidated: admitted.just_invalidated,
        manifest: loaded.manifest,
    })
}

/// Attach admission (D8) for a running VM instance.
fn check_vm_attach(vm: &devcroft::vm::VmCliInstance, cmd: &str) -> Result<(), i32> {
    let cwd = std::env::current_dir().map_err(|e| {
        eprintln!("devcroft {cmd}: cannot determine current directory: {e}");
        1
    })?;
    devcroft::trust::check_vm_attach(
        &vm.meta.sandbox_name,
        &cwd,
        &vm.meta.project_root,
        vm.meta.trusted_manifest_sha256.as_deref(),
    )
    .map_err(|msg| {
        eprintln!("devcroft {cmd}: config: {msg}");
        2
    })
}

/// Check attach admission (D8) for an already-healthy sandbox. Refusals go
/// to `stderr` via the caller only, exit code 2.
fn check_attach_if_healthy(sandbox_name: &str, cwd: &std::path::Path) -> Result<(), (String, i32)> {
    let paths = devcroft::lifecycle::StatePaths::new(sandbox_name).map_err(|e| {
        (
            format!("resolving state paths for '{sandbox_name}': {e}"),
            1,
        )
    })?;
    let healthy = matches!(
        devcroft::lifecycle::health(&paths)
            .map_err(|e| (format!("checking '{sandbox_name}' health: {e}"), 1))?,
        devcroft::lifecycle::Health::Healthy(_)
    );
    if !healthy {
        return Ok(());
    }
    if let Some(meta) = devcroft::lifecycle::read_meta(&paths.meta)
        .map_err(|e| (format!("reading metadata for '{sandbox_name}': {e}"), 1))?
    {
        devcroft::trust::check_attach(sandbox_name, cwd, &meta)
            .map_err(|msg| (format!("config: {msg}"), 2))?;
    }
    Ok(())
}

/// `devcroft trust [--sandbox <name>] [--revoke] [--yes] [--sha256 <hex>]`
/// (`add-manifest-approval` D10).
fn cli_trust(args: &[String]) -> i32 {
    use std::io::{IsTerminal, Write};
    const USAGE: &str = "devcroft trust: usage: devcroft trust [--sandbox <name>] [--revoke] [--yes] [--sha256 <hex>]";
    if own_sandbox_dir().is_some() {
        eprintln!(
            "devcroft trust: config: `trust` is a host command and cannot run inside a sandbox"
        );
        return 2;
    }
    let mut sandbox_flag: Option<String> = None;
    let mut revoke = false;
    let mut yes = false;
    let mut expected_sha: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return 0;
            }
            "--revoke" => {
                revoke = true;
                i += 1;
            }
            "--yes" | "-y" => {
                yes = true;
                i += 1;
            }
            "--sandbox" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                sandbox_flag = Some(val.clone());
                i += 2;
            }
            arg if arg.starts_with("--sandbox=") => {
                sandbox_flag = Some(arg["--sandbox=".len()..].to_string());
                i += 1;
            }
            "--sha256" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("{USAGE}");
                    return 2;
                };
                expected_sha = Some(val.to_ascii_lowercase());
                i += 2;
            }
            arg if arg.starts_with("--sha256=") => {
                expected_sha = Some(arg["--sha256=".len()..].to_ascii_lowercase());
                i += 1;
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
    }

    let cwd = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("devcroft trust: cannot determine current directory: {e}");
            return 1;
        }
    };
    let project_root = match sandbox_flag.as_deref() {
        Some(name) => {
            let Ok(paths) = devcroft::lifecycle::StatePaths::new(name) else {
                eprintln!("devcroft trust: config: invalid sandbox name {name:?}");
                return 2;
            };
            match devcroft::lifecycle::read_meta(&paths.meta) {
                Ok(Some(meta)) => std::path::PathBuf::from(meta.project_root),
                Ok(None) => match devcroft::config::discover(&cwd) {
                    Ok(p) => p.parent().unwrap_or(&cwd).to_path_buf(),
                    Err(_) => {
                        eprintln!(
                            "devcroft trust: config: sandbox `{name}` not found and no devcroft.toml discovered from {}",
                            cwd.display()
                        );
                        return 2;
                    }
                },
                Err(e) => {
                    eprintln!("devcroft trust: state: {e}");
                    return 1;
                }
            }
        }
        None => match devcroft::config::discover(&cwd) {
            Ok(p) => p.parent().unwrap_or(&cwd).to_path_buf(),
            Err(_) => {
                eprintln!(
                    "devcroft trust: config: no devcroft.toml found from {}",
                    cwd.display()
                );
                return 2;
            }
        },
    };

    if revoke {
        match devcroft::trust::revoke(&project_root) {
            Ok(Some(rec)) => {
                println!(
                    "devcroft: revoked approval for {} (was {})",
                    rec.canonical_root, rec.approved_sha256
                );
                return 0;
            }
            Ok(None) => {
                println!(
                    "devcroft: no approval record exists for {}",
                    project_root.display()
                );
                return 0;
            }
            Err(e) => {
                eprintln!("devcroft trust: state: {e}");
                return 1;
            }
        }
    }

    let loaded = match devcroft::config::load_verified_at(&project_root) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("devcroft trust: config: {e}");
            return 2;
        }
    };
    let has_own_netns = devcroft::trust::default_has_own_netns();
    let grants = devcroft::trust::summarize_grants(&loaded.manifest, has_own_netns);
    let previous = devcroft::trust::read_record(&project_root).ok().flatten();
    let diff = devcroft::trust::diff_grants(previous.as_ref(), &grants);
    let canon_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.clone());

    println!("checkout: {}", canon_root.display());
    println!("manifest: {}", loaded.path.display());
    println!("sha256:   {}", loaded.sha256);
    println!("provider: {}", loaded.manifest.env.provider);
    if devcroft::trust::is_evaluator_or_dynamic_provider(&loaded.manifest.env.provider) {
        println!(
            "note: approving this manifest also lets `{}` evaluate the repository's \
             definitions on the host during `up`.",
            loaded.manifest.env.provider
        );
    }
    println!("effective grants:");
    if grants.is_empty() {
        println!("  (none beyond workspace, provider, and baseline)");
    } else {
        for g in &grants {
            println!("  {}: {}", g.key, g.summary);
        }
    }
    if let Some(d) = &diff {
        println!(
            "previous record: {} ({})",
            d.previous_state, d.previous_sha256
        );
        for g in &d.added {
            println!("  + {}: {}", g.key, g.summary);
        }
        for g in &d.removed {
            println!("  - {}: {}", g.key, g.summary);
        }
    }

    let is_tty = std::io::stdout().is_terminal();
    if is_tty && !yes {
        print!("Approve this manifest for this checkout? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            eprintln!("devcroft trust: could not read confirmation");
            return 1;
        }
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            println!("devcroft: not approved");
            return 1;
        }
    } else {
        if !yes {
            eprintln!(
                "devcroft trust: config: non-interactive approval requires `--yes --sha256 <hex>`"
            );
            return 2;
        }
        let Some(ref want) = expected_sha else {
            eprintln!(
                "devcroft trust: config: non-interactive approval requires `--sha256 <hex>` \
                 matching the manifest bytes on disk ({})",
                loaded.sha256
            );
            return 2;
        };
        if want != &loaded.sha256 {
            eprintln!(
                "devcroft trust: config: `--sha256` does not match manifest bytes\n  \
                 expected: {want}\n    actual: {}",
                loaded.sha256
            );
            return 2;
        }
    }

    match devcroft::trust::approve(&loaded, has_own_netns) {
        Ok((rec, _)) => {
            println!(
                "devcroft: approved {} for {} (checkout id written to {})",
                rec.approved_sha256,
                rec.canonical_root,
                devcroft::trust::CHECKOUT_ID_REL
            );
            0
        }
        Err(e) => {
            eprintln!("devcroft trust: state: {e}");
            1
        }
    }
}

fn maybe_auto_up(sandbox_name: &str, cwd: &std::path::Path) -> Result<(), (String, i32)> {
    let paths = devcroft::lifecycle::StatePaths::new(sandbox_name).map_err(|e| {
        (
            format!("resolving state paths for '{sandbox_name}': {e}"),
            1,
        )
    })?;
    let healthy = matches!(
        devcroft::lifecycle::health(&paths)
            .map_err(|e| (format!("checking '{sandbox_name}' health: {e}"), 1))?,
        devcroft::lifecycle::Health::Healthy(_)
    );
    if healthy {
        // Resolve checkout and enforce attach admission BEFORE returning (D8).
        if let Some(meta) = devcroft::lifecycle::read_meta(&paths.meta)
            .map_err(|e| (format!("reading metadata for '{sandbox_name}': {e}"), 1))?
        {
            devcroft::trust::check_attach(sandbox_name, cwd, &meta)
                .map_err(|msg| (format!("config: {msg}"), 2))?;
        }
        return Ok(());
    }

    let Ok((name, _)) = devcroft::config::load_sandbox_name(cwd) else {
        return Ok(());
    };
    // The manifest found by walking up from `cwd` might not even be the
    // one for the sandbox the user actually named — don't `up` an
    // unrelated project just because its devcroft.toml happened to be
    // the nearest one.
    if name != sandbox_name {
        return Ok(());
    }
    let (manifest, project_root) = discover_manifest(cwd).map_err(|msg| {
        (
            format!("starting sandbox '{sandbox_name}': config: {msg}"),
            2,
        )
    })?;

    // The same user configuration explicit `up` reads, so a credential or
    // broker it needs is checked (and refused) the same way.
    let config = devcroft::config::load_user_config()
        .map_err(|e| (format!("starting sandbox '{sandbox_name}': config: {e}"), 2))?;
    let tools = devcroft::tooling::select(None, &config).map_err(|e| {
        (
            format!("starting sandbox '{sandbox_name}': provider: {e}"),
            3,
        )
    })?;
    let existing_agent_active = devcroft::lifecycle::read_meta(&paths.meta)
        .ok()
        .flatten()
        .is_some_and(|m| m.agent_state != devcroft::lifecycle::AgentMetaState::Unset);
    let catalog = if config.agent.is_some() || existing_agent_active {
        Some(devcroft::agent_package::Catalog::load().map_err(|e| {
            (
                format!("starting sandbox '{sandbox_name}': {e}"),
                e.exit_code(),
            )
        })?)
    } else {
        None
    };
    let flags = devcroft::agent_package::AgentCliFlags::default();
    let manifest_sandbox_name = manifest.sandbox.name.clone();
    let agent_opts = catalog
        .as_ref()
        .map(|catalog| devcroft::lifecycle::UpAgentOptions {
            flags: &flags,
            user_config: &config,
            catalog,
            cwd,
            manifest_sandbox_name: &manifest_sandbox_name,
            materialize_opts: Default::default(),
            store: None,
            credential_opts: None,
        });
    eprintln!("devcroft: sandbox '{sandbox_name}' is not up; starting it...");
    devcroft::lifecycle::up(
        &manifest,
        &project_root,
        &devcroft::lifecycle::UpOptions {
            tools: tools.as_ref(),
            credentials: &config.credentials,
            brokers: &config.brokers,
            agent: agent_opts.as_ref(),
            ..devcroft::lifecycle::UpOptions::default()
        },
    )
    .map(|_| ())
    .map_err(|e| {
        (
            format!("starting sandbox '{sandbox_name}': {e}"),
            up_error_code(&e),
        )
    })
}

/// Runs post-restriction, inside the boundary `nono wrap` just applied
/// (CLAUDE.md's listener-before-restriction ordering: the fd was created
/// by `up`, before restriction, and inherited across nono's exec — this
/// is the load-bearing trick the task 1.1/1.2 spike proved out). Never
/// returns under normal operation.
/// The egress relay's listener, bound now if `up` asked for one (or taken
/// from the fd fleet's init helper bound), with the proxy socket it relays
/// to. Shared by the keeper and the provisioning process, each of which
/// must bind it before it restricts itself; see `keeper_main`.
fn take_relay() -> Option<(std::net::TcpListener, std::path::PathBuf)> {
    std::env::var("DEVCROFT_PROXY_RELAY_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .zip(std::env::var("DEVCROFT_PROXY_SOCKET").ok())
        .and_then(|(port, sock)| {
            // A fleet agent's keeper starts already restricted (its init
            // helper applied the policy), so it cannot bind here: the
            // helper bound the relay before restricting and handed it over.
            // Taken first, and made close-on-exec, since sessions must not
            // inherit it.
            if let Some(fd) = std::env::var("DEVCROFT_PROXY_RELAY_FD")
                .ok()
                .and_then(|fd| fd.parse::<RawFd>().ok())
            {
                // SAFETY: the helper placed a bound TCP listener at `fd`
                // for this process alone.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                let l = unsafe { std::net::TcpListener::from_raw_fd(fd) };
                return Some((l, std::path::PathBuf::from(sock)));
            }
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => Some((l, std::path::PathBuf::from(sock))),
                Err(e) => {
                    // Not fatal: the sandbox comes up without egress
                    // rather than not at all, and the failure is named
                    // rather than surfacing later as an opaque refused
                    // connection.
                    eprintln!(
                        "devcroft keeper: could not bind egress relay on 127.0.0.1:{port}: {e}"
                    );
                    None
                }
            }
        })
}

/// What the activation script exports, captured to the sandbox home
/// (`lifecycle::hooks::ActivationCapture`). Shared by the keeper and the
/// provisioning process, so the one that runs the script and the one that
/// adopts its exports agree on where the dump is.
fn activation_capture(
    sandbox_home: Option<&str>,
) -> Option<devcroft::lifecycle::hooks::ActivationCapture> {
    sandbox_home.map(|home| {
        let exe = std::env::args_os()
            .next()
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("devcroft"));
        devcroft::lifecycle::hooks::ActivationCapture {
            exe,
            out: std::path::Path::new(home).join(".devcroft-activation-env"),
            before: std::env::vars_os()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        }
    })
}

/// `__provision`: the provider's activation script, run under the
/// provisioning policy in its own process (`lifecycle::up::run_provisioning`).
/// The keeper's startup up to its hooks, and nothing after: bind the relay,
/// drop devcroft's internals, restrict, move `HOME`, then run the script with
/// its exports captured for the keeper to adopt. Exits with its status; a
/// failure is reported on the line `up` reads, as a failing hook in the
/// keeper is.
fn provision_main() -> ! {
    let relay = take_relay();
    let sandbox_home = std::env::var("DEVCROFT_SANDBOX_HOME").ok();
    // Where what the script exported goes: a pipe `up` holds the other end
    // of. Close-on-exec at once, so the script, and anything it leaves
    // running, never holds it (`sandbox-provisioning` P3). Absent under
    // fleet, which still uses a file in the sandbox's home.
    let exports = std::env::var(devcroft::lifecycle::ACTIVATION_FD_ENV)
        .ok()
        .and_then(|n| n.parse::<RawFd>().ok())
        .map(|fd| {
            // SAFETY: an fd `up` passed this process for this purpose.
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd)
            }
        });
    // SAFETY: single-threaded until the relay thread below.
    unsafe {
        for internal in [
            "DEVCROFT_SANDBOX_HOME",
            "DEVCROFT_PROXY_RELAY_FD",
            devcroft::lifecycle::ACTIVATION_FD_ENV,
        ] {
            std::env::remove_var(internal);
        }
    }
    self_restrict();
    if let Some(home) = &sandbox_home {
        // SAFETY: as above; `self_restrict` spawns no thread.
        unsafe { std::env::set_var("HOME", home) };
    }
    if let Some((listener, socket_path)) = relay {
        std::thread::spawn(move || {
            devcroft::proxy::server::relay_to_host_proxy(listener, socket_path);
        });
    }
    let Ok(script) = std::env::var("DEVCROFT_HOOK_ACTIVATION") else {
        std::process::exit(0);
    };
    let shell = std::env::var("DEVCROFT_SHELL").unwrap_or_else(|_| "sh".to_string());
    let root = std::env::var("DEVCROFT_SERVICES_ROOT").unwrap_or_else(|_| ".".to_string());
    let capture = activation_capture(sandbox_home.as_deref());
    match devcroft::lifecycle::hooks::run_activation(
        &LocalSessionBackend,
        &shell,
        std::path::Path::new(&root),
        &script,
        capture.as_ref(),
    )
    .and_then(|overlay| {
        let (Some(overlay), Some(capture)) = (overlay, &capture) else {
            return Ok(());
        };
        match exports {
            Some(mut pipe) => std::io::Write::write_all(
                &mut pipe,
                &serde_json::to_vec(&overlay).expect("EnvOverlay serializes"),
            )
            .map_err(|e| devcroft::lifecycle::hooks::HookError::Failed {
                name: "activation",
                detail: format!("handing what it exported to `up`: {e}"),
            }),
            None => devcroft::lifecycle::hooks::record_activation(capture, &overlay),
        }
    }) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            println!(
                "{}{e}",
                devcroft::lifecycle::hooks::KEEPER_HOOK_FAILURE_PREFIX
            );
            std::process::exit(1);
        }
    }
}

/// `__materialize`: an artifact provider's installer, run under the
/// materialization policy (`lifecycle::materialize`,
/// `add-confined-materialization` C1). Binds the relay, restricts itself,
/// then runs the installer with exactly the environment it was handed and
/// exits with its status. Nothing of this process's own environment reaches
/// the installer: not the plan, not the host's `HOME`.
fn materialize_main() -> ! {
    let relay = take_relay();
    let request: devcroft::lifecycle::Installer =
        match std::env::var(devcroft::lifecycle::MATERIALIZE_REQUEST_ENV)
            .map_err(|e| e.to_string())
            .and_then(|json| serde_json::from_str(&json).map_err(|e| e.to_string()))
        {
            Ok(request) => request,
            Err(e) => {
                eprintln!("devcroft materialize: reading the request: {e}");
                std::process::exit(1);
            }
        };
    // SAFETY: single-threaded until the relay thread below.
    unsafe {
        for internal in [
            devcroft::lifecycle::MATERIALIZE_REQUEST_ENV,
            "DEVCROFT_PROXY_RELAY_PORT",
            "DEVCROFT_PROXY_SOCKET",
            "DEVCROFT_PROXY_RELAY_FD",
        ] {
            std::env::remove_var(internal);
        }
    }
    self_restrict();
    if let Some((listener, socket_path)) = relay {
        std::thread::spawn(move || {
            devcroft::proxy::server::relay_to_host_proxy(listener, socket_path);
        });
    }
    let mut command = std::process::Command::new(&request.program);
    command
        .args(&request.args)
        .env_clear()
        .envs(&request.env)
        .stdin(std::process::Stdio::null());
    // Opened after restriction, so only a path the policy lets it write.
    if let Some(path) = &request.stdout {
        match std::fs::File::create(path) {
            Ok(file) => {
                command.stdout(file);
            }
            Err(e) => {
                eprintln!("devcroft materialize: {}: {e}", path.display());
                std::process::exit(127);
            }
        }
    }
    let status = command.status();
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or_else(|| {
            128 + std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0)
        })),
        Err(e) => {
            eprintln!(
                "devcroft materialize: starting {}: {e}",
                request.program.display()
            );
            std::process::exit(127);
        }
    }
}

fn keeper_main(fd: RawFd, ssh_fd: RawFd, keys_fd: Option<RawFd>) -> ! {
    // Bound *before* `self_restrict`, and this is the one thing that has
    // to happen first. A network-isolated sandbox reaches the host's
    // egress proxy through a unix socket (the only thing that crosses a
    // network namespace), and something inside the namespace has to
    // present that as an ordinary TCP proxy endpoint for `HTTP_PROXY` to
    // mean anything. Binding here rather than after restriction is the
    // same listener-before-restriction ordering the control and SSH
    // sockets already rely on — the keeper never needs bind permission
    // for a socket it already holds.
    //
    // Absent when this sandbox is not isolated, in which case
    // `HTTP_PROXY` points straight at the host proxy's own port and no
    // relay is needed.
    let relay = take_relay();

    // The keeper's next action, before reconstructing the listener
    // fds or anything else: applies the compiled policy to *this*
    // process, irreversibly (`use-nono-library` task group 4; lifecycle
    // spec: "The keeper restricts itself with no intermediate process").
    // Landlock/Seatbelt restrictions apply to the calling process and are
    // inherited by every child it spawns afterward — hooks, services,
    // sessions — so nothing project-supplied can start before this runs.
    // **Read the internals and remove them before anything spawns a thread.**
    // Sessions inherit the keeper's environment. The SSH host key used to
    // travel in it, and `env` inside a sandbox printed it
    // (`own-sandbox-environment`); it now comes on a pipe (below).
    //
    // Here rather than in `ssh::start`, and by value rather than by lookup,
    // because `remove_var` is only sound while this process is
    // single-threaded — which it is until the relay spawn below, and nowhere
    // after.
    // Read here with the other internals, for the same single-threaded reason.
    let sandbox_home = std::env::var("DEVCROFT_SANDBOX_HOME").ok();
    let provisioned = std::env::var_os("DEVCROFT_ACTIVATION_PROVISIONED").is_some();
    // What the provisioned script exported, as `up` read it from the pipe
    // only it held; absent under fleet, which leaves a file instead.
    let provisioned_overlay = std::env::var(devcroft::lifecycle::ACTIVATION_OVERLAY_ENV)
        .ok()
        .map(|json| serde_json::from_str::<devcroft::keeper::EnvOverlay>(&json));
    // On a pipe `up` wrote and closed (`lifecycle::ssh_key_pipe`), never in
    // the environment: on macOS another process can read this one's initial
    // environment (`KERN_PROCARGS2`), and removing a variable doesn't change
    // it. Measured: a session read the host key out of the keeper's.
    let ssh_keys = keys_fd.and_then(|fd| {
        // SAFETY: an fd `up` passed this process for this purpose, read once.
        let mut keys = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
        let mut text = String::new();
        std::io::Read::read_to_string(&mut keys, &mut text).ok()?;
        let (host, authorized) = text.split_once('\0')?;
        Some((host.to_owned(), authorized.to_owned()))
    });
    if let Ok(raw) = std::env::var("DEVCROFT_PROTECTED_BROKER_VARS") {
        let protected: Vec<String> = raw
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        devcroft::keeper::set_protected_env_vars(protected);
    }
    // SAFETY: no thread has been spawned yet in this process — the relay
    // spawn below is the first, and `self_restrict` spawns none.
    unsafe {
        std::env::remove_var("DEVCROFT_SANDBOX_HOME");
        std::env::remove_var("DEVCROFT_ACTIVATION_PROVISIONED");
        std::env::remove_var("DEVCROFT_PROTECTED_BROKER_VARS");
        std::env::remove_var(devcroft::lifecycle::ACTIVATION_OVERLAY_ENV);
        // Taken above if present; a session has no use for the number.
        std::env::remove_var("DEVCROFT_PROXY_RELAY_FD");
    }

    self_restrict();

    // **`HOME` moves only now, and the ordering is the whole trick.**
    //
    // `self_restrict` above resolved the compiled policy's `~/...` entries —
    // the baseline denials for `~/.ssh`, `~/.aws`, devcroft's own data dir —
    // against `std::env::var("HOME")`, which had to be the *host's* home for
    // any of them to mean what they say. Changing `HOME` before that point
    // would have re-pointed every one of them at a directory inside the
    // project, quietly turning the credential denials into nonsense.
    //
    // Afterwards the keeper never reads `HOME` again, and sessions inherit
    // this environment — so this is the one moment where the two requirements
    // do not conflict. Every session path funnels through here, which the six
    // separate `SpawnRequest` construction sites would not have.
    //
    // SAFETY: still single-threaded — the relay spawn below is the first
    // thread, and `self_restrict` spawns none.
    if let Some(home) = &sandbox_home {
        unsafe {
            std::env::set_var("HOME", home);
        }
    }

    if let Some((listener, socket_path)) = relay {
        std::thread::spawn(move || {
            devcroft::proxy::server::relay_to_host_proxy(listener, socket_path);
        });
    }

    // A fleet agent's ingress sockets (`fleet::supervisor`, host mapping):
    // bound by the supervisor before restriction, inherited like the two
    // listeners below, one per exposed service, each bridged to that
    // service's port on this namespace's loopback. Close-on-exec before
    // anything here starts a child, for the reason given below.
    let ingress: Vec<(RawFd, u16)> = std::env::var("DEVCROFT_INGRESS")
        .ok()
        .map(|v| {
            v.split(',')
                .filter_map(|pair| pair.split_once(':'))
                .filter_map(|(fd, port)| Some((fd.parse().ok()?, port.parse().ok()?)))
                .collect()
        })
        .unwrap_or_default();
    // SAFETY: single-threaded prologue; see the other removals above.
    unsafe { std::env::remove_var("DEVCROFT_INGRESS") };
    for (fd, port) in ingress {
        // SAFETY: the supervisor placed a bound unix listener at `fd` for
        // this process alone.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        let listener = unsafe { UnixListener::from_raw_fd(fd) };
        std::thread::spawn(move || devcroft::proxy::server::bridge_unix_to_tcp(listener, port));
    }

    // SAFETY: `up` created both listeners before restriction, cleared
    // their FD_CLOEXEC, and passed the fd numbers as this process's argv
    // — they are ours alone to take ownership of.
    //
    // **And close-on-exec again, before anything here starts a child.**
    // FD_CLOEXEC was cleared so this process could inherit them, and
    // nothing set it back, so every hook, service and session inherited the
    // keeper's control and SSH listeners (measured: fds 5 and 6 in a
    // session). With them, project code could `accept()` a later
    // `devcroft exec` or `shell` meant for the keeper, over a protocol whose
    // only boundary is the socket's permissions.
    for listener_fd in [fd, ssh_fd] {
        // SAFETY: setting a flag on an fd this process owns.
        unsafe { libc::fcntl(listener_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    let ssh_listener = unsafe { UnixListener::from_raw_fd(ssh_fd) };

    // `keeper_main` only ever runs under the `process` tier: the
    // `hardened` tier's host-side control server (`hardened_keeper_main`)
    // does not go through this entrypoint at all, so
    // `LocalSessionBackend` is the only backend reachable here.
    let keeper = Keeper::new(listener, Arc::new(LocalSessionBackend));
    // Must run before anything else spawns a thread — including the ssh
    // server below, whose tokio runtime spawns its own worker-thread pool
    // immediately. `install_shutdown_handler` blocks SIGTERM/SIGINT/
    // SIGHUP on *this* thread specifically so every thread created after
    // it inherits that block; a thread created before it would inherit
    // the signals unblocked instead, and a `SIGTERM` sent to the process
    // could then land on that thread and kill it via the kernel's default
    // disposition before the graceful-shutdown logic below ever runs —
    // exactly what broke `down`'s "terminate live sessions" guarantee the
    // first time ssh startup was ordered ahead of this.
    install_shutdown_handler(Arc::clone(keeper.registry()));

    // Services start here — at keeper startup, before hooks, which `up`
    // runs only once this process is responsive. The keeper owns their
    // lifetime because `up` cannot: it exits, and anything it started
    // over the control socket would be escalated seconds later.
    //
    // Registered in the same registry sessions use, which is what makes
    // teardown work without new machinery: `install_shutdown_handler`
    // above already terminates every registered process group on
    // SIGTERM, so `down` reaps process-compose (and, through it, the
    // services) exactly the way it reaps a live shell.
    // **Hooks run here, before services, and this ordering is the point**
    // (`fix-service-hook-ordering`). They used to run in `up`, over the
    // control socket, once this process was responsive — which read as
    // "services first" but was in fact neither order: the two raced, and
    // the hook won by ~9 ms because process-compose needs that long to
    // boot. A trivial hook won that race and a real one lost it.
    //
    // Running them here makes the ordering structural rather than
    // probable: one process, one sequence, and `up`'s existing
    // `wait_until_responsive` poll becomes the wait, because nothing
    // below has run yet and the accept loop is further down still.
    //
    // A failure exits before any service starts, so the sandbox does not
    // come up half-provisioned; `up` reports it by reading the line
    // below out of this process's log.
    // The brew prefix before and after the hooks: what appeared in between
    // was installed by a hook, since no session or service exists yet (task
    // 4.11). `up` sets `HOMEBREW_PREFIX` when the sandbox has a prefix; a
    // provider's own value is ignored.
    let brew_prefix = std::env::var_os("HOMEBREW_PREFIX")
        .map(std::path::PathBuf::from)
        .filter(|p| devcroft::brew_prefix::is_sandbox_prefix(p));
    let brew_before = brew_prefix.as_deref().map(devcroft::brew_prefix::installed);
    if let Err(e) = run_keeper_hooks(
        &LocalSessionBackend,
        sandbox_home.as_deref(),
        provisioned,
        provisioned_overlay,
    ) {
        eprintln!(
            "{}{e}",
            devcroft::lifecycle::hooks::KEEPER_HOOK_FAILURE_PREFIX
        );
        std::process::exit(1);
    }
    if let (Some(prefix), Some(before)) = (brew_prefix.as_deref(), brew_before.as_deref()) {
        let added =
            devcroft::brew_prefix::new_kegs(before, &devcroft::brew_prefix::installed(prefix));
        if !added.is_empty()
            && let Ok(json) = serde_json::to_string(&added)
        {
            println!("{}{json}", devcroft::brew_prefix::HOOK_INSTALLS_LINE);
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
    }

    start_services_if_requested(Arc::clone(keeper.registry()), Arc::new(LocalSessionBackend));

    // Best-effort (task 6.1): a broken ssh handoff logs to this process's
    // own stderr (redirected by `up` to `<state>/<name>/keeper.log`) and
    // leaves ssh unavailable for this sandbox rather than taking the
    // whole keeper down — exec/shell must keep working regardless.
    match ssh_keys {
        Some((host_key_pem, authorized_key_pem)) => devcroft::ssh::start(
            ssh_listener,
            Arc::new(LocalSessionBackend),
            host_key_pem,
            authorized_key_pem,
        ),
        // Same degradation as before: no ssh for this sandbox rather than no
        // sandbox, since exec/shell must keep working regardless.
        None => eprintln!("devcroft: ssh: key material not provided; ssh server disabled"),
    }

    let _ = keeper.serve();
    std::process::exit(0);
}

/// Runs the egress proxy (add-egress-proxy). Unlike `keeper_main`, this
/// process never self-restricts — see `proxy`'s module doc for why it
/// cannot: it needs genuine outbound reach to every allowlisted host,
/// which a `NetworkMode::ProxyOnly` self-restriction would itself deny.
/// Never returns under normal operation.
fn egress_proxy_main(port_fd: RawFd, unix_fd: RawFd) -> ! {
    // Under `test-support`, a guard route per redirected broker route
    // (`proxy::server::test_origin_guard`).
    #[cfg(feature = "test-support")]
    let mut origin_guards = Vec::new();
    // Brokered credentials, from stdin (`proxy::spawn_at` writes them and
    // closes it). **First, before any thread exists**: each value is put
    // in this process's environment for `nono-proxy`'s `env://` source,
    // and `set_var` is only sound while nothing else can read the
    // environment. A variable set at runtime is not in the block the
    // kernel shows as `/proc/<pid>/environ`, which holds what exec gave.
    let routes = {
        let mut text = zeroize::Zeroizing::new(String::new());
        if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut text) {
            eprintln!("devcroft __egress_proxy: reading routes: {e}");
            std::process::exit(1);
        }
        let brokers: Vec<devcroft::proxy::BrokerRoute> = if text.trim().is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&text).unwrap_or_else(|e| {
                eprintln!("devcroft __egress_proxy: routes are not valid: {e}");
                std::process::exit(1);
            })
        };
        let mut routes = Vec::new();
        for (i, b) in brokers.into_iter().enumerate() {
            let var = format!("DEVCROFT_BROKERED_{i}");
            let value = zeroize::Zeroizing::new(b.value.clone());
            // SAFETY: single-threaded here; no thread has been started yet.
            unsafe { std::env::set_var(&var, value.as_str()) };
            routes.push((devcroft::proxy::server::broker_route(&b, &var), var));
            #[cfg(feature = "test-support")]
            origin_guards.extend(devcroft::proxy::server::test_origin_guard(&b));
            drop(zeroize::Zeroizing::new(b.value));
        }
        routes
    };

    // A fleet agent's proxy exits with its agent; `up`'s has no lifeline.
    #[cfg(target_os = "linux")]
    devcroft::fleet::lifeline::watch();
    let allow: Vec<String> = std::env::var("DEVCROFT_EGRESS_ALLOW")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| {
            eprintln!("devcroft __egress_proxy: DEVCROFT_EGRESS_ALLOW missing or invalid");
            std::process::exit(1);
        });
    let log_path = std::env::var("DEVCROFT_EGRESS_LOG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            eprintln!("devcroft __egress_proxy: DEVCROFT_EGRESS_LOG missing");
            std::process::exit(1);
        });
    let token = std::env::var("DEVCROFT_EGRESS_TOKEN").unwrap_or_else(|_| {
        eprintln!("devcroft __egress_proxy: DEVCROFT_EGRESS_TOKEN missing");
        std::process::exit(1);
    });
    // Set by the fleet supervisor for an agent's proxy; absent for `up`'s.
    let label = std::env::var("DEVCROFT_EGRESS_LABEL").ok();

    let (route_configs, credential_vars): (Vec<_>, Vec<_>) = routes.into_iter().unzip();
    let expected_routes = route_configs.len();
    // Declarative, so never counted in `loaded_routes` (no credential).
    #[cfg(feature = "test-support")]
    let route_configs: Vec<_> = route_configs.into_iter().chain(origin_guards).collect();
    let proxy = match devcroft::proxy::server::start(
        allow,
        log_path,
        token.clone(),
        label,
        route_configs,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("devcroft __egress_proxy: {e}");
            std::process::exit(1);
        }
    };
    // `nono-proxy` loaded every credential during `start`; a route whose
    // credential did not load would serve its placeholder to nothing, so
    // that is a failed start, not a degraded one.
    if proxy.loaded_routes() != expected_routes {
        eprintln!(
            "devcroft __egress_proxy: {} of {expected_routes} brokered credentials loaded",
            proxy.loaded_routes()
        );
        std::process::exit(1);
    }
    // Loaded: the environment copy is no longer needed. Other threads exist
    // now, but none of them reads the environment, so removal is sound.
    for var in credential_vars {
        // SAFETY: nothing in this process reads the environment after
        // `start`; `nono-proxy` holds its own copy of each value.
        unsafe { std::env::remove_var(var) };
    }

    // The unix listener a network-isolated sandbox reaches the proxy
    // through, bridged into `nono-proxy`'s TCP port with the token added.
    // SAFETY: `crate::proxy::spawn_at` bound this listener before exec and
    // cleared its FD_CLOEXEC; ours alone to take ownership of.
    let unix_listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(unix_fd) };
    let tcp_port = proxy.port;
    std::thread::spawn(move || {
        devcroft::proxy::server::bridge_unix_to_proxy(unix_listener, tcp_port, token);
    });

    // Last: the port goes to `spawn_at` only once both listeners serve, so
    // `up` never hands a sandbox a port nothing answers on.
    // SAFETY: `spawn_at` passed the pipe's write end with FD_CLOEXEC
    // cleared, and this process is its only holder now.
    let mut report = unsafe { std::fs::File::from_raw_fd(port_fd) };
    if std::io::Write::write_all(&mut report, format!("{tcp_port}\n").as_bytes()).is_err() {
        eprintln!("devcroft __egress_proxy: could not report the port");
        std::process::exit(1);
    }
    drop(report);
    loop {
        std::thread::park();
    }
}

/// Deserializes the `CapabilityPlan` `up` handed down via
/// `DEVCROFT_CAPABILITY_PLAN`, resolves it against this process's own
/// working directory (which `spawn_keeper` set to the project root — the
/// same value the plan's paths were validated against host-side before
/// `up` ever spawned this process), and applies it to the current
/// process. Failure at any step is fatal: exits rather than continuing
/// unrestricted, matching the lifecycle spec's "Failure to restrict is
/// fatal" requirement — `up`'s own `wait_until_responsive` timeout is
/// what turns this into a reported keeper-layer failure, since nothing
/// reads this process's exit code directly.
fn self_restrict() {
    let plan_json = std::env::var("DEVCROFT_CAPABILITY_PLAN").unwrap_or_else(|_| {
        eprintln!("devcroft keeper: DEVCROFT_CAPABILITY_PLAN not set");
        std::process::exit(1);
    });
    let plan: devcroft::policy::CapabilityPlan =
        serde_json::from_str(&plan_json).unwrap_or_else(|e| {
            eprintln!("devcroft keeper: parsing DEVCROFT_CAPABILITY_PLAN: {e}");
            std::process::exit(1);
        });
    // Not a secret — it is this sandbox's own policy, which its occupant could
    // enumerate by trying — but it has no business in a session's environment
    // either, and `own-sandbox-environment`'s rule is that what the sandbox
    // sees is decided rather than left over.
    // SAFETY: called from `keeper_main`'s single-threaded prologue; the first
    // thread spawn happens after it returns.
    unsafe {
        std::env::remove_var("DEVCROFT_CAPABILITY_PLAN");
    }
    let project_root = std::env::current_dir().unwrap_or_else(|e| {
        eprintln!("devcroft keeper: determining project root: {e}");
        std::process::exit(1);
    });
    let caps = plan.to_capability_set(&project_root).unwrap_or_else(|e| {
        eprintln!("devcroft keeper: building capability set: {e}");
        std::process::exit(1);
    });
    if let Err(e) = nono::Sandbox::apply_auto(&caps) {
        eprintln!("devcroft keeper: applying sandbox: {e}");
        std::process::exit(1);
    }
}

/// Starts the generated process-compose config as a supervised child,
/// when `up` asked for it via `DEVCROFT_START_SERVICES`.
///
/// Runs the config `up` wrote host-side; this process never generates it,
/// and never parses a provider manifest — that all happened in the
/// trusted phase. Failure is deliberately non-fatal: the `services` delta
/// spec requires a failed service not to take the sandbox down, so a
/// problem here is logged (to the keeper log `up` redirects) and
/// `exec`/`shell`/SSH keep working.
fn start_services_if_requested(registry: Arc<Registry>, backend: Arc<dyn SessionBackend>) {
    if std::env::var("DEVCROFT_START_SERVICES").as_deref() != Ok("1") {
        return;
    }
    // The config lives in the project root because that is the only
    // location the sandbox can both write and read — `/tmp` is write-only
    // under the baseline profile and the state dir is baseline-denied
    // outright. Named absolutely, from the root `up` passed down: at the
    // hardened tier this process runs on the *host* and the path is
    // resolved by `runsc exec --cwd` inside the sandbox, where a relative
    // path would be resolved against the wrong side of the boundary (and
    // `--cwd` requires an absolute one regardless). The project root is a
    // bind mount at the identical path inside the sandbox, so a single
    // absolute string is correct at both tiers.
    let root = std::path::PathBuf::from(
        std::env::var("DEVCROFT_SERVICES_ROOT").unwrap_or_else(|_| ".".to_string()),
    );
    // Artifacts live in a per-sandbox subdirectory of the root, so two
    // sandboxes sharing a project root stay separated — see
    // `services::artifact_dir`.
    let name = std::env::var("DEVCROFT_SANDBOX_NAME").unwrap_or_default();
    let config = devcroft::services::config_path(&root, &name)
        .to_string_lossy()
        .into_owned();
    let log = devcroft::services::log_path(&root, &name)
        .to_string_lossy()
        .into_owned();
    let sock = devcroft::services::socket_path(&root, &name)
        .to_string_lossy()
        .into_owned();

    let req = devcroft::keeper::protocol::SpawnRequest {
        // Both the executable and its arguments come from the seam
        // (`decouple-service-supervisor`), not from literals here. The flags
        // and the reasoning behind each now live with the implementation.
        //
        // **What a second supervisor would additionally need here**, noted
        // because this is the least obvious of the four call sites: this
        // code runs in the *keeper*, across an exec boundary from `up`, and
        // takes its instructions from environment variables. With one
        // supervisor it can simply ask the seam and get the same answer `up`
        // would have. With two it would have to be *told* which — a name
        // carried across that boundary and resolved back to an
        // implementation on this side.
        cmd: devcroft::services::supervisor().binary().to_string(),
        args: devcroft::services::supervisor().spawn_args(
            std::path::Path::new(&config),
            std::path::Path::new(&sock),
            std::path::Path::new(&log),
        ),
        cwd: root.to_string_lossy().into_owned(),
        env: std::collections::BTreeMap::new(),
        unset_env: Vec::new(),
        temp_env: Vec::new(),
        pty: None,
    };

    match backend.spawn(&req) {
        Ok(spawned) => {
            let id = registry.insert(spawned.pgid, "process-compose (services)".to_string());
            eprintln!("services started session={id} pgid={}", spawned.pgid);
            // The child is intentionally leaked rather than waited on:
            // the registry now owns its pgid for teardown, and reaping it
            // here would block the keeper's startup path forever.
            std::mem::forget(spawned);
        }
        Err(e) => {
            eprintln!("services failed to start: {e}");
        }
    }
}

/// Runs the hooks `up` handed down, in the order it listed them, before
/// any service starts.
///
/// Reads them from the environment rather than from a file because the
/// state directory is baseline-denied to this process — see
/// `hooks::KEEPER_HOOK_FAILURE_PREFIX`, which documents the same
/// constraint from the other direction. An absent variable means the
/// hook was not declared *or* `--skip-hooks` was passed; the keeper does
/// not distinguish them, and does not need to.
fn run_keeper_hooks(
    backend: &dyn devcroft::keeper::SessionBackend,
    sandbox_home: Option<&str>,
    provisioned: bool,
    overlay: Option<serde_json::Result<devcroft::keeper::EnvOverlay>>,
) -> Result<(), devcroft::lifecycle::hooks::HookError> {
    // The order is `up`'s, restated here rather than carried, because it
    // is a property of what the hooks *are* — the provider's script
    // prepares the environment the manifest's hooks then use.
    const ORDER: [&str; 3] = ["activation", "post_create", "post_start"];
    let hooks: Vec<(&'static str, String)> = ORDER
        .iter()
        .filter_map(|name| {
            let value = std::env::var(format!("DEVCROFT_HOOK_{}", name.to_uppercase())).ok()?;
            // `name` is one of the three literals above, so this borrow
            // is of a `'static` str despite the loop.
            let name: &'static str = match *name {
                "activation" => "activation",
                "post_create" => "post_create",
                _ => "post_start",
            };
            Some((name, value))
        })
        .collect();
    // Before the empty check: with the activation script provisioned and no
    // hook of the manifest's own, there is nothing left to run, and the
    // first version returned here without adopting what it exported.
    let capture = activation_capture(sandbox_home);
    // The script already ran, under the provisioning policy in its own
    // process (`up`'s `run_provisioning`): adopt what it exported.
    match overlay {
        Some(Ok(overlay)) => devcroft::keeper::set_activation_env(overlay),
        Some(Err(e)) => {
            return Err(devcroft::lifecycle::hooks::HookError::Failed {
                name: "activation",
                detail: format!("what it exported reached the keeper malformed: {e}"),
            });
        }
        None if provisioned => {
            if let Some(capture) = &capture {
                devcroft::lifecycle::hooks::adopt_activation(capture);
            }
        }
        None => {}
    }
    if hooks.is_empty() {
        return Ok(());
    }
    let shell = std::env::var("DEVCROFT_SHELL").unwrap_or_else(|_| "sh".to_string());
    let root = std::env::var("DEVCROFT_SERVICES_ROOT").unwrap_or_else(|_| ".".to_string());
    // What the activation script exports must reach sessions
    // (`keeper::session::EnvOverlay`). The dump goes in the sandbox's own
    // home, which it can write; the binary is this one, by the absolute path
    // `up` and fleet's init helper both exec it by, so no `/proc` is needed.
    // The home is passed in, not looked up: `keeper_main` removes
    // `DEVCROFT_SANDBOX_HOME` from the environment while it is still
    // single-threaded, so it is gone by now (the first version looked it up
    // here, found nothing, and captured nothing, in every real keeper).
    devcroft::lifecycle::hooks::run_in_keeper(
        backend,
        &shell,
        std::path::Path::new(&root),
        &hooks,
        capture.as_ref(),
    )
}

/// `down`/`rm` (lifecycle::terminate) signal this process directly, then
/// wait for it to actually exit before touching its state files — so the
/// contract here is: on SIGTERM/SIGINT/SIGHUP, terminate every live
/// session's process group (grace period, then SIGKILL) and exit. The
/// supervisor's own outer grace period (`lifecycle::terminate::GRACE_PERIOD`,
/// 5s) is sized to leave this inner one room to finish first.
/// The process groups of the services the supervisor is running, asked
/// of the supervisor itself.
///
/// **Why this is needed at all**, and why the registry cannot supply it:
/// the registry holds one entry, process-compose, and the shutdown
/// handler kills its *process group*. A service process is not in that
/// group — process-compose puts each one in its own — so the escalation
/// never reached them. A service that ignores SIGTERM therefore outlived
/// `down`, got reparented to init, and kept running, against the
/// `services` spec's "no service process started by it remains alive on
/// the host". Found by task 3.6's test; every earlier service test used
/// a process that dies on SIGTERM, which hid it completely.
///
/// **Delegating this to process-compose does not work**, measured rather
/// than assumed. Its config takes a per-process `shutdown.timeout`, which
/// reads exactly like the escalation this needs. Against a real
/// process-compose 1.116.0, with devcroft not involved at all and ten
/// seconds to act, a service trapping SIGTERM survived and the supervisor
/// itself hung after logging "Caught terminated — Shutting down the
/// running processes...". So the guarantee has to be devcroft's, which is
/// what the spec says anyway: verified by observing process absence, not
/// by trusting a stop command.
///
/// Queried before any signal is sent, because afterwards the supervisor
/// is dying and its API goes with it. Returns empty when this sandbox
/// declares no services, when the socket is unreachable, or when a
/// service has no pid (never started, already exited) — in each case
/// there is nothing extra to kill and the registry's own group covers it.
///
/// Process tier only, and correct that way: at the hardened tier the
/// services run inside gVisor with their own pid namespace, where these
/// pids are meaningless — that tier's shutdown tears down the `runsc`
/// sandbox itself, which takes every process in it.
fn service_process_groups() -> Vec<libc::pid_t> {
    if std::env::var("DEVCROFT_START_SERVICES").as_deref() != Ok("1") {
        return Vec::new();
    }
    let root = std::path::PathBuf::from(
        std::env::var("DEVCROFT_SERVICES_ROOT").unwrap_or_else(|_| ".".to_string()),
    );
    let name = std::env::var("DEVCROFT_SANDBOX_NAME").unwrap_or_default();
    let socket = devcroft::services::socket_path(&root, &name);

    let Ok(states) = devcroft::services::supervisor().query(&socket) else {
        return Vec::new();
    };
    states
        .into_iter()
        .filter_map(|s| s.pid)
        .filter(|pid| *pid > 0)
        .map(|pid| pid as libc::pid_t)
        // Used as a *process group* id, not a pid: measured against a
        // real process-compose, each service's pid is its own group
        // leader, which is precisely why they escape the registry's
        // sweep — and killing the group also reaps whatever the service
        // itself spawned. If a future process-compose stopped doing
        // that, `kill(-pid)` would simply find no such group and fail
        // harmlessly, with the registry's own group sweep still covering
        // the service (it would then be inside it). Degrades safely
        // either way rather than depending on the observation holding.
        .collect()
}

fn install_shutdown_handler(registry: Arc<Registry>) {
    // The same grace a disconnected session gets, not a second copy of
    // the number: `services::SHUTDOWN_TIMEOUT_SECS` is defined relative
    // to it (process-compose must reap its children before devcroft
    // reaps process-compose), and two independently-maintained constants
    // is how that relationship silently breaks.
    const SESSION_GRACE: std::time::Duration = devcroft::keeper::DEFAULT_GRACE_PERIOD;

    // Signal handlers can only safely do async-signal-safe work (no
    // locks, no allocation) — Registry::snapshot needs both. So instead
    // of a handler, block these signals on every thread (a mask set here,
    // before `keeper.serve()` spawns any per-connection threads, is
    // inherited by all of them) and have one dedicated thread block in
    // `sigwait`, which delivers the signal through an ordinary blocking
    // call on a normal thread — safe to do anything from.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            panic!(
                "blocking shutdown signals: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    std::thread::spawn(move || {
        let mut received: libc::c_int = 0;
        if unsafe { libc::sigwait(&set, &mut received) } != 0 {
            return;
        }

        // Service pids are collected *before* anything is signalled,
        // while the supervisor is still alive to answer — see
        // `service_process_groups` for why the registry alone is not
        // enough.
        let service_pgids = service_process_groups();

        for (_, info) in registry.snapshot() {
            unsafe {
                libc::kill(-info.pgid, libc::SIGTERM);
            }
        }
        for pgid in &service_pgids {
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
        }

        // Until everything signalled is gone, or the grace runs out. This was
        // a fixed sleep, so every `down` took the whole grace even with
        // nothing running (measured: 1.9 s for an idle sandbox).
        let groups: Vec<libc::pid_t> = registry
            .snapshot()
            .into_iter()
            .map(|(_, info)| info.pgid)
            .chain(service_pgids.iter().copied())
            .collect();
        let alive = |pgid: libc::pid_t| {
            // SAFETY: signal 0 only checks; it delivers nothing.
            let r = unsafe { libc::kill(-pgid, 0) };
            r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        };
        let deadline = std::time::Instant::now() + SESSION_GRACE;
        while groups.iter().any(|g| alive(*g)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        for (_, info) in registry.snapshot() {
            unsafe {
                libc::kill(-info.pgid, libc::SIGKILL);
            }
        }
        for pgid in &service_pgids {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        std::process::exit(0);
    });
}
