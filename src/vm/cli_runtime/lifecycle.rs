//! `up`, `status`, `down`, `rm` and `logs` for a VM instance, and the processes
//! behind them.

use super::*;

/// A guard against a helper that hangs while it hashes the boot artifacts (a
/// store disk is 6 GiB); a helper that fails exits, which is seen at once.
pub(super) const VERIFY_TIMEOUT: Duration = Duration::from_secs(300);

/// From the start of the VM itself to a guest keeper that answers.
pub(super) const BOOT_TIMEOUT: Duration = Duration::from_secs(45);

/// What the helper logs once its inputs are verified and it starts the VM.
pub(super) const HELPER_BOOT_EVENT: &str = "\"event\":\"vmm-build-enter\"";

/// A hook may install dependencies; one that runs longer than this is stuck.
pub(super) const HOOK_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// The guest script that resolves every base name by `PATH` (never a shell
/// builtin) and by absolute path, printing `name<TAB>form<TAB>path<TAB>real`.
pub(super) fn provenance_probe_script() -> String {
    let mut s = String::from("set +e\n");
    for name in crate::runtime::BASE_NAMES {
        s.push_str(&format!(
            "p=; o=$IFS; IFS=:; for d in $PATH; do if [ -x \"$d/{name}\" ]; then p=\"$d/{name}\"; break; fi; done; IFS=$o; \
             printf '%s\\t%s\\t%s\\t%s\\n' {name} {BY_NAME} \"$p\" \"$([ -n \"$p\" ] && realpath \"$p\" 2>/dev/null)\"\n"
        ));
        for abs in crate::runtime::absolute_paths(name) {
            s.push_str(&format!(
                "if [ -e {abs} ]; then printf '%s\\t%s\\t%s\\t%s\\n' {name} {abs} {abs} \"$(realpath {abs} 2>/dev/null)\"; \
                 else printf '%s\\t%s\\t\\t\\n' {name} {abs}; fi\n"
            ));
        }
    }
    s
}

/// Where the guest keeps what an artifact provider installed
/// (`src/vm/prepare_vm.rs`).
pub(super) const GUEST_ARTIFACT_ROOT: &str = "/nix/artifacts";

/// Classify one probe line by native's own rule
/// ([`crate::runtime::provenance::in_store`]).
pub(super) fn classify_guest_resolution(path: &str, real: &str, provider: &str) -> Provenance {
    if path.is_empty() {
        return Provenance::Absent {
            reason: Absence::NotPresent,
        };
    }
    if real == "/guest-runtime" {
        return Provenance::Runtime {
            generation: crate::runtime::GENERATION,
            path: path.to_owned(),
        };
    }
    let real = if real.is_empty() { path } else { real };
    in_store(
        Path::new(real),
        Some(Path::new(GUEST_ARTIFACT_ROOT)),
        provider,
    )
    .unwrap_or_else(|| Provenance::Image {
        path: real.to_owned(),
    })
}

pub(super) fn parse_provenance(raw: &str, provider: &str) -> Record {
    let entries = raw
        .lines()
        .filter_map(|line| {
            let mut f = line.split('\t');
            let (name, lookup, path, real) =
                (f.next()?, f.next()?, f.next()?, f.next().unwrap_or(""));
            Some(Entry {
                name: name.to_owned(),
                lookup: lookup.to_owned(),
                provenance: classify_guest_resolution(path, real, provider),
            })
        })
        .collect();
    Record {
        revision: crate::runtime::BASE_NAMES_REVISION,
        entries,
        native: None,
    }
}

/// Run the provenance probe in a ready guest; the shell is read from the
/// keeper's environment as the guest resolved it.
pub(super) fn probe_guest_provenance(
    keeper_socket: &Path,
    cwd: &Path,
    provider: &str,
) -> Result<(Record, Option<String>), VmCliError> {
    let script = format!(
        "{}printf 'SHELL\\t%s\\n' \"$SHELL\"\n",
        provenance_probe_script()
    );
    let client = VmKeeperClient::new(keeper_socket, Duration::from_secs(30));
    let mut session = client
        .open_session(crate::keeper::protocol::SpawnRequest {
            cmd: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script],
            cwd: cwd.to_string_lossy().into_owned(),
            env: BTreeMap::new(),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        })
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    session
        .close_stdin()
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let mut out = Vec::new();
    loop {
        match session
            .read_frame()
            .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?
        {
            crate::keeper::protocol::Frame::Stdout(b) if out.len() < 1 << 20 => {
                out.extend_from_slice(&b)
            }
            crate::keeper::protocol::Frame::Exit(_) => break,
            _ => {}
        }
    }
    let text = String::from_utf8_lossy(&out);
    let shell = text
        .lines()
        .find_map(|l| l.strip_prefix("SHELL\t"))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let records = text
        .lines()
        .filter(|l| !l.starts_with("SHELL\t"))
        .collect::<Vec<_>>()
        .join("\n");
    Ok((parse_provenance(&records, provider), shell))
}

pub(super) fn choose_instance_dir(controller_dir: &Path) -> Result<PathBuf, VmCliError> {
    if let Some(parent) = controller_dir.parent() {
        fs::create_dir_all(parent).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let candidate = canon_parent.join("vm-inst");
        if candidate.join("control.sock").as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
            return Ok(candidate);
        }
    }

    // macOS `HOME` or test temp roots can make `<data_dir>/<name>/vm-inst/control.sock`
    // exceed `sun_path` (104 bytes on Darwin). Fall back to a per-uid private directory
    // under `/tmp` whose canonical path (`/private/tmp/dc-vm-<uid>-<hash12>/control.sock`)
    // is always ~54 bytes (`<= 100`).
    let digest = crate::vm::sha256::sha256_hex(controller_dir.to_string_lossy().as_bytes());
    let uid = unsafe { libc::geteuid() };
    let tmp_base = fs::canonicalize(Path::new("/tmp")).unwrap_or_else(|_| PathBuf::from("/tmp"));
    let fallback = tmp_base.join(format!("dc-vm-{uid}-{}", &digest[..12]));
    if fallback.join("control.sock").as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "instance socket path {} exceeds {MAX_SOCKET_PATH_BYTES} bytes",
                fallback.join("control.sock").display()
            ),
        ));
    }
    Ok(fallback)
}

pub(super) fn parse_guest_state_from_ready(greeting: &str) -> Option<u64> {
    let rest = greeting.strip_prefix("READY ")?;
    for tok in rest.split_whitespace() {
        if let Some(val) = tok.strip_prefix("state=") {
            return val.parse::<u64>().ok();
        }
    }
    None
}

/// Connects to `guest/init.c`'s vsock control channel, reads the initial `READY 1 state=<N>`
/// greeting, and verifies a `PING <nonce>` / `PONG <nonce>` round-trip.
pub fn probe_live_control(
    control_socket: &Path,
    timeout: Duration,
) -> Result<LiveControlReply, TransportError> {
    let mut stream = UnixStream::connect(control_socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut greeting = String::new();
    let n = (&mut reader)
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut greeting)?;
    if n == 0 || !greeting.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before READY greeting".into(),
        ));
    }
    let greeting_trimmed = greeting.trim_end_matches(['\r', '\n']).to_owned();
    let guest_state = parse_guest_state_from_ready(&greeting_trimmed).ok_or_else(|| {
        TransportError::ControlProtocol(format!("unexpected control greeting `{greeting_trimmed}`"))
    })?;

    let token = random_hex(8);
    let req = format!("PING {token}\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reply = String::new();
    let rn = reader
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut reply)?;
    if rn == 0 || !reply.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before PONG reply".into(),
        ));
    }
    let expected = format!("PONG {token}");
    let reply_trimmed = reply.trim_end_matches(['\r', '\n']);
    if reply_trimmed != expected {
        return Err(TransportError::ControlProtocol(format!(
            "unexpected PING reply `{reply_trimmed}` (expected `{expected}`)"
        )));
    }

    Ok(LiveControlReply {
        guest_state,
        greeting: greeting_trimmed,
    })
}

/// Sends `SHUTDOWN <state> <64-hex-nonce>` to `guest/init.c` and verifies `SYNCED <state> <nonce>`.
pub fn send_live_shutdown(
    control_socket: &Path,
    nonce_64_hex: &str,
    timeout: Duration,
) -> Result<(u64, String), TransportError> {
    let mut stream = UnixStream::connect(control_socket)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut greeting = String::new();
    let n = (&mut reader)
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut greeting)?;
    if n == 0 || !greeting.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before READY greeting".into(),
        ));
    }
    let greeting_trimmed = greeting.trim_end_matches(['\r', '\n']);
    let guest_state = parse_guest_state_from_ready(greeting_trimmed).ok_or_else(|| {
        TransportError::ControlProtocol(format!("unexpected control greeting `{greeting_trimmed}`"))
    })?;

    let req = format!("SHUTDOWN {guest_state} {nonce_64_hex}\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reply = String::new();
    let rn = reader
        .take((MAX_CONTROL_LINE + 2) as u64)
        .read_line(&mut reply)?;
    if rn == 0 || !reply.ends_with('\n') {
        return Err(TransportError::ControlProtocol(
            "control socket closed before SYNCED acknowledgement".into(),
        ));
    }
    let reply_trimmed = reply.trim_end_matches(['\r', '\n']).to_owned();
    let expected = format!("SYNCED {guest_state} {nonce_64_hex}");
    if reply_trimmed != expected {
        return Err(TransportError::ControlProtocol(format!(
            "shutdown rejected or mismatched: got `{reply_trimmed}`, expected `{expected}`"
        )));
    }
    Ok((guest_state, reply_trimmed))
}

pub(crate) fn terminate_owned_helper_group(id: &HostProcessIdentity, grace: Duration) {
    if !is_owned_helper_alive(id) {
        return;
    }
    let pid = id.pid as libc::pid_t;
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    while is_owned_helper_alive(id) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if is_owned_helper_alive(id) {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_millis(500);
        while is_owned_helper_alive(id) && Instant::now() < kill_deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The helper and proxy an `up` has started. Until `up` has recorded them, an
/// error must stop them: nothing else could find them to do it.
#[derive(Default)]
pub(super) struct StartedProcesses(Vec<HostProcessIdentity>);

impl StartedProcesses {
    fn recorded(&mut self) {
        self.0.clear();
    }
}

impl Drop for StartedProcesses {
    fn drop(&mut self) {
        for id in self.0.iter().rev() {
            terminate_owned_helper_group(id, Duration::from_secs(1));
        }
    }
}

/// Whether a test that is about the VM itself runs a `flox` project that has no
/// Flox environment on the bundle's toolchain. A default build has no such path.
pub(super) fn uses_bundle_toolchain(provider: &str, project_root: &Path) -> bool {
    #[cfg(feature = "test-support")]
    {
        provider == "flox"
            && !project_root.join(".flox").exists()
            && std::env::var_os("DEVCROFT_TEST_VM_BUNDLE_TOOLCHAIN").is_some_and(|v| v == "1")
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = (provider, project_root);
        false
    }
}

/// How long to wait for a VM. Hashing the boot artifacts takes as long as the
/// disk and the machine's load make it, so the boot limit starts only when the
/// helper reports that it is done.
pub(in crate::vm) struct ReadyLimit {
    log: PathBuf,
    /// The log is appended to, so an earlier boot's events come before this.
    offset: u64,
    deadline: Instant,
    booting: bool,
}

impl ReadyLimit {
    /// Call before the helper starts writing to `log`.
    pub(in crate::vm) fn before_spawn(log: &Path) -> Self {
        Self {
            log: log.to_path_buf(),
            offset: fs::metadata(log).map_or(0, |m| m.len()),
            deadline: Instant::now() + VERIFY_TIMEOUT,
            booting: false,
        }
    }

    /// The phase that ran out of time, if one did.
    pub(in crate::vm) fn exceeded(&mut self) -> Option<&'static str> {
        if !self.booting && self.boot_started() {
            self.booting = true;
            self.deadline = Instant::now() + BOOT_TIMEOUT;
        }
        (Instant::now() >= self.deadline).then_some(if self.booting {
            "booting"
        } else {
            "verifying the boot artifacts"
        })
    }

    fn boot_started(&self) -> bool {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut new = Vec::new();
        fs::File::open(&self.log)
            .and_then(|mut f| {
                f.seek(SeekFrom::Start(self.offset))?;
                f.read_to_end(&mut new)
            })
            .is_ok()
            && String::from_utf8_lossy(&new).contains(HELPER_BOOT_EVENT)
    }
}

/// Where hook output goes; `logs` shows it.
pub(super) fn hooks_log_path(controller_dir: &Path) -> PathBuf {
    controller_dir.join("hooks.log")
}

/// Run one manifest hook in the guest as a session of its own, with a session's
/// environment, in the project root. Its output goes to the hooks log.
pub(super) fn run_guest_hook(
    instance: &VmCliInstance,
    cwd: &Path,
    name: &'static str,
    cmd: &str,
) -> Result<(), VmCliError> {
    use crate::keeper::protocol::{Frame, SpawnRequest};
    use std::io::Write as _;
    let failed = |detail: String| {
        VmCliError::layered(
            ErrorLayer::Keeper,
            format!(
                "{}; its output is in `devcroft logs`",
                crate::lifecycle::HookError::Failed { name, detail }
            ),
        )
    };
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(hooks_log_path(&instance.meta.controller_dir))
        .map_err(|e| VmCliError::StateIo(format!("hooks log: {e}")))?;
    let io = |e: std::io::Error| VmCliError::StateIo(format!("hooks log: {e}"));
    writeln!(log, "[hook {name}] $ {cmd}").map_err(io)?;
    let started = Instant::now();
    let mut session = VmKeeperClient::new(instance.keeper_socket(), HOOK_TIMEOUT)
        .open_session(SpawnRequest {
            cmd: instance
                .meta
                .shell
                .clone()
                .unwrap_or_else(|| "/bin/sh".to_owned()),
            args: vec!["-c".to_owned(), cmd.to_owned()],
            cwd: cwd.to_string_lossy().into_owned(),
            env: vm_session_env(instance),
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        })
        .map_err(|e| failed(e.to_string()))?;
    session.close_stdin().map_err(|e| failed(e.to_string()))?;
    let status = loop {
        if started.elapsed() > HOOK_TIMEOUT {
            return Err(failed(format!(
                "still running after {}s",
                HOOK_TIMEOUT.as_secs()
            )));
        }
        match session.read_frame().map_err(|e| failed(e.to_string()))? {
            Frame::Stdout(b) | Frame::Stderr(b) => log.write_all(&b).map_err(io)?,
            Frame::Exit(status) => break status,
            _ => {}
        }
    };
    match (status.signal, status.code) {
        (None, Some(0)) => Ok(()),
        (Some(signal), _) => Err(failed(format!("killed by signal {signal}"))),
        (None, Some(code)) => Err(failed(format!("exited with status {code}"))),
        (None, None) => Err(failed("exited with unknown status".to_owned())),
    }
}

/// Brings up or cold-restarts an opt-in VM sandbox on a qualified host.
pub fn up_vm_instance(
    sandbox_name: &str,
    project_root: &Path,
    provider: &str,
    opts: &VmUpOptions,
) -> Result<VmUpOutcome, VmCliError> {
    if !(1..=8).contains(&opts.vcpus) || !(128..=4096).contains(&opts.memory_mib) {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "VM resources require --vm-vcpus in 1..=8 and --vm-memory in 128..=4096 MiB",
        ));
    }
    if opts.network_default_allow {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "VM sandboxes do not allow unrestricted `network.default = \"allow\"`; use `network.default = \"deny\"` with explicit `network.allow` hosts via the host egress proxy",
        ));
    }
    validate_vm_egress_allow(&opts.egress_allow)?;
    check_vm_listen(&opts.listen, &opts.egress_allow)?;
    let plan = plan_vm_authority(
        project_root,
        &opts.egress_allow,
        &opts.env_forward,
        &opts.direct_credentials,
        opts.vcpus,
        opts.memory_mib,
    )?;
    if let Some(refusal) = plan.refusal() {
        return Err(VmCliError::layered(ErrorLayer::Config, refusal));
    }
    // From here the proxy, brokers and session environment use the compiled
    // authority, never the manifest's lists directly.
    let opts = &VmUpOptions {
        egress_allow: plan.granted_egress.clone(),
        ..opts.clone()
    };
    let (resolved_direct_env, disclosed_credentials) =
        validate_and_resolve_direct_env(opts, &plan.granted_forward)?;
    check_vm_brokers(opts)?;

    let state_paths = StatePaths::new(sandbox_name)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e.to_string()))?;
    let project = ProjectIdentity::from_root(project_root)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let grants =
        RuntimeGrantStore::load().map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let ctrl_dir = vm_controller_dir(sandbox_name)?;
    let existing_vm = load_vm_instance(sandbox_name)?;
    let native_meta_exists = state_paths.meta.is_file() && existing_vm.is_none();
    if native_meta_exists {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "sandbox '{sandbox_name}' already exists as a native process-tier instance; run `devcroft rm {sandbox_name}` or use `--name` before starting a VM instance"
            ),
        ));
    }

    if let Some(old) = existing_vm.as_ref()
        && old.meta.shares.is_empty()
        && !opts.recreate
    {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "VM sandbox '{sandbox_name}' was created before VM mode shared the project into the guest, and its files are on a private workspace disk; run `devcroft runtime export-disk {sandbox_name} --out <path>` for anything left on it, then `devcroft up --runtime vm --recreate`"
            ),
        ));
    }

    let existing_runtime = existing_vm
        .as_ref()
        .map(|inst| match inst.state.runtime_kind {
            RuntimeKind::Native => ExistingRuntime::Native,
            RuntimeKind::Vm { target, adapter } => ExistingRuntime::Vm { target, adapter },
        });

    guard_new_vm_creation(
        VmRollbackPolicy {
            creation_disabled: opts.rollback_disabled,
        },
        existing_runtime,
    )?;

    let decision = resolve_runtime(&RuntimeRequest {
        project: &project,
        provider,
        existing_instance: existing_runtime,
        explicit_vm_opt_in: true,
        policy_mode: RuntimePolicyMode::OptInVm,
        grants: &grants,
        host: current_host_platform(),
        stdin_is_terminal: false,
    })
    .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let (guest_target, vm_adapter) = match decision.runtime {
        RuntimeKind::Vm { target, adapter } => (target, adapter),
        RuntimeKind::Native => {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "sandbox '{sandbox_name}' is already bound to the native runtime; cannot switch to VM"
                ),
            ));
        }
    };

    let bundle_toolchain = uses_bundle_toolchain(provider, project_root);
    if !bundle_toolchain {
        crate::vm::prepare_vm::check_provider(provider, project_root, guest_target)?;
    }

    let _lock = acquire_lifecycle_lock(&state_paths.lifecycle_lock)
        .map_err(|e| VmCliError::StateIo(format!("acquiring lifecycle lock: {e}")))?;

    // Again under the lock: another `up` may have finished while this waited.
    let existing_vm = load_vm_instance(sandbox_name)?;

    // Check if an existing VM instance is already healthy with matching egress/env config.
    if let Some(existing) = existing_vm.clone() {
        let helper_alive = existing
            .state
            .host_process
            .as_ref()
            .is_some_and(is_owned_helper_alive);
        let proxy_ok = if opts.egress_allow.is_empty() {
            existing.meta.egress_allow.is_empty()
        } else {
            existing.meta.egress_allow == opts.egress_allow
                && existing
                    .meta
                    .proxy_process
                    .as_ref()
                    .is_some_and(is_owned_helper_alive)
        };
        let same_env = brokers_match_session(&existing.meta.broker_sessions, &opts.brokers)
            && existing.meta.direct_env == resolved_direct_env
            && existing.meta.listen == opts.listen
            && existing.meta.user.as_ref() == Some(&opts.user)
            && existing.meta.disclosed_credentials == disclosed_credentials
            // An instance that started approved stops being reusable once
            // that approval is gone; an untrusted one stays as it is.
            && (existing.meta.trusted_manifest_sha256.is_none()
                || existing.meta.trusted_manifest_sha256 == opts.trusted_manifest_sha256);
        // An `up` that was interrupted in its hooks is not up.
        if helper_alive && proxy_ok && same_env && !existing.meta.hooks_pending && !opts.recreate {
            let live_ctrl = probe_live_control(&existing.control_socket(), CONTROL_IO_TIMEOUT);
            let live_keeper =
                VmKeeperClient::new(existing.keeper_socket(), CONTROL_IO_TIMEOUT).query();
            if live_ctrl.is_ok() && live_keeper.is_ok() {
                return Ok(VmUpOutcome {
                    instance: existing,
                    already_up: true,
                    restarted: false,
                });
            }
        }
    }

    // Resolve and strictly verify trusted artifacts BEFORE creating/restarting instance disks.
    let (manifest_path, trusted_root) = resolve_vm_manifest_path(opts.manifest_path.as_deref())?;
    let manifest_text = fs::read_to_string(&manifest_path).map_err(|e| {
        VmCliError::layered(
            ErrorLayer::Backend,
            format!("{}: {e}", manifest_path.display()),
        )
    })?;
    let artifact_manifest = TrustedArtifactManifestV1::from_json_str(&manifest_text)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    artifact_manifest
        .check_controller_compatible(env!("CARGO_PKG_VERSION"))
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let packaged = artifact_manifest
        .packaged_layout(&trusted_root, project.as_path())
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let (helper_path, _) = verify_artifact_file(
        "helper",
        &packaged.helper,
        &artifact_manifest.artifacts.helper.sha256,
    )?;
    let (kernel_path, kernel_sha) = verify_artifact_file(
        "kernel",
        &packaged.kernel,
        &artifact_manifest.artifacts.kernel.sha256,
    )?;
    let (initramfs_path, initramfs_sha) = verify_artifact_file(
        "initramfs",
        &packaged.initramfs,
        &artifact_manifest.artifacts.initramfs.sha256,
    )?;
    let (runtime_path, runtime_sha) = verify_artifact_file(
        "runtime_image",
        &packaged.runtime_image,
        &artifact_manifest.artifacts.runtime_image.sha256,
    )?;
    let protect = vm_protections(project_root, opts.trusted_manifest_sha256.is_some(), true)?;
    // Preparation copies the flake's tracked files into the store, the
    // manifest among them, so there it is read-only instead of hidden.
    let prep_protect: Vec<HelperProtection> = protect
        .iter()
        .map(|p| HelperProtection {
            path: p.path.clone(),
            access: ProtectedAccess::ReadOnly,
        })
        .collect();
    // The project's environment is prepared from its own definition in a
    // preparation VM; the bundle's workload image is not its toolchain.
    let prepared = if let Some(prepared_provider) =
        crate::vm::prepare_vm::PreparedProvider::from_name(provider).filter(|_| !bundle_toolchain)
    {
        let (Some(seed_entry), Some(seed_path)) = (
            &artifact_manifest.artifacts.store_seed,
            &packaged.store_seed,
        ) else {
            return Err(VmCliError::layered(
                ErrorLayer::Provider,
                format!(
                    "this VM bundle has no store seed, so a {provider} environment cannot be prepared; install one with `devcroft runtime bundle install --prep-image <path> --store-seed <path>`"
                ),
            ));
        };
        let prep_started = Instant::now();
        let workspace =
            fs::canonicalize(project_root).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let store =
            crate::vm::prepare_vm::prepare_nix_store(&crate::vm::prepare_vm::NixPreparation {
                provider: prepared_provider,
                sandbox_name,
                project_root: &workspace,
                home: &crate::services::artifact_dir(&workspace, sandbox_name).join("home"),
                temp: &crate::runtime::local_temp::path(&state_paths.root),
                controller_dir: &ctrl_dir,
                helper: &helper_path,
                kernel: HelperArtifactInput {
                    path: kernel_path.clone(),
                    sha256: kernel_sha.clone(),
                },
                initramfs: HelperArtifactInput {
                    path: initramfs_path.clone(),
                    sha256: initramfs_sha.clone(),
                },
                runtime: HelperArtifactInput {
                    path: runtime_path.clone(),
                    sha256: runtime_sha.clone(),
                },
                preparation_image: HelperArtifactInput {
                    path: packaged.preparation_image.clone(),
                    sha256: artifact_manifest.artifacts.preparation_image.sha256.clone(),
                },
                store_seed: seed_path,
                store_seed_sha256: &seed_entry.sha256,
                protect: &prep_protect,
            })?;
        println!(
            "devcroft: environment: {}, store {} ({} in {:.1}s)",
            prepared_provider.definition(),
            &store.recipe[..16],
            if store.reused { "reused" } else { "prepared" },
            prep_started.elapsed().as_secs_f64()
        );
        if provider == "flox"
            && let Some(warning) = crate::provider::flox::profile_warning(project_root)
        {
            eprintln!("devcroft: warning: {warning}");
        }
        // One warning for what the native tier would also have run.
        let hook = crate::vm::prepare_vm::skipped_scripts(prepared_provider, project_root)?;
        let services = (!store.services.is_empty())
            .then(|| format!("the {provider} services ({})", store.services.join(", ")));
        let missing: Vec<String> = hook
            .map(str::to_owned)
            .into_iter()
            .chain(services)
            .collect();
        if !missing.is_empty() {
            eprintln!(
                "devcroft: warning: VM mode does not run {} yet; start what you need with `devcroft exec`",
                missing.join(" or ")
            );
        }
        Some(store)
    } else {
        None
    };
    // The project is shared into the guest, so a bundle's `data_seed` (the
    // private workspace disk the copy model used) is no longer attached.
    let (workload_path, workload_sha) = match &prepared {
        Some(store) => (Some(store.disk.clone()), Some(store.sha256.clone())),
        None => match (&artifact_manifest.artifacts.workload, &packaged.workload) {
            (Some(w_entry), Some(w_path)) => {
                let (w_canon, w_sha) = verify_artifact_file("workload", w_path, &w_entry.sha256)?;
                (Some(w_canon), Some(w_sha))
            }
            _ => (None, None),
        },
    };

    let boot_sha_input = match &workload_sha {
        Some(w_sha) => format!("{kernel_sha}:{initramfs_sha}:{runtime_sha}:{w_sha}"),
        None => format!("{kernel_sha}:{initramfs_sha}:{runtime_sha}"),
    };
    let boot_artifact_sha256 = crate::vm::sha256::sha256_hex(boot_sha_input.as_bytes());
    let private_disk_id = format!("vm-state-{sandbox_name}");

    if opts.recreate
        && let Some(existing) = existing_vm.as_ref()
    {
        if existing
            .state
            .host_process
            .as_ref()
            .is_some_and(is_owned_helper_alive)
            || existing
                .meta
                .proxy_process
                .as_ref()
                .is_some_and(is_owned_helper_alive)
        {
            down_vm_instance_inner(existing)?;
        }
        let _ = fs::remove_file(&existing.meta.private_disk);
        if let Some(ws) = &existing.meta.workspace_disk {
            let _ = fs::remove_file(ws);
        }
        let _ = fs::remove_file(existing.state_file());
        let _ = fs::remove_file(cli_meta_path(&existing.meta.controller_dir));
    }

    let (
        instance_dir,
        private_disk,
        workspace_disk,
        next_generation,
        ssh_identity_file,
        ssh_known_hosts,
        restarted,
    ) = if !opts.recreate
        && let Some(existing) = load_vm_instance(sandbox_name)?
    {
        // Clean dead/stale helper or proxy sockets before cold restart.
        if existing
            .state
            .host_process
            .as_ref()
            .is_some_and(is_owned_helper_alive)
            || existing
                .meta
                .proxy_process
                .as_ref()
                .is_some_and(is_owned_helper_alive)
        {
            down_vm_instance_inner(&existing)?;
        }
        let plan = prepare_cold_restart(
            &existing.instance_paths(),
            guest_target,
            vm_adapter,
            &private_disk_id,
        )?;
        cleanup_stale_sockets(&existing.meta.instance_dir);
        let canonical_disk = fs::canonicalize(&plan.preserved_private_disk)
            .map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let preserved_workspace: Option<PathBuf> = None;
        (
            existing.meta.instance_dir,
            canonical_disk,
            preserved_workspace,
            plan.next_generation,
            existing.meta.ssh_identity_file,
            existing.meta.ssh_known_hosts,
            true,
        )
    } else {
        let inst_dir = choose_instance_dir(&ctrl_dir)?;
        if inst_dir.exists() {
            cleanup_stale_sockets(&inst_dir);
        }
        let endpoints = prepare_instance_layout(&ctrl_dir, &inst_dir)
            .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
        let disk_path = endpoints.instance_dir.join("state.img");
        create_zeroed_private_disk(&disk_path, PRIVATE_STATE_DISK_BYTES)?;
        let instance_id_hex = random_hex(16);
        let ssh_keys = VmSshKeyMaterial::generate(
            &endpoints.controller_dir,
            &format!("{sandbox_name}.devcroft"),
            &instance_id_hex,
        )
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
        ssh_keys
            .bootstrap_seed
            .write_to_disk(&disk_path)
            .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
        let canonical_disk =
            fs::canonicalize(&disk_path).map_err(|e| VmCliError::StateIo(e.to_string()))?;
        let seeded_workspace: Option<PathBuf> = None;
        (
            endpoints.instance_dir,
            canonical_disk,
            seeded_workspace,
            1u64,
            ssh_keys.client_private_key,
            ssh_keys.known_hosts,
            false,
        )
    };

    cleanup_stale_sockets(&instance_dir);
    let endpoints = prepare_instance_layout(&ctrl_dir, &instance_dir)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    let (proxy_proc, proxy_log, broker_sessions, launch_proxy_socket) =
        if opts.egress_allow.is_empty() {
            (None, None, Vec::new(), None)
        } else {
            let exe = env::current_exe().map_err(|e| {
                VmCliError::layered(
                    ErrorLayer::Backend,
                    format!("resolving current devcroft binary for egress proxy: {e}"),
                )
            })?;
            let proxy_socket = endpoints.instance_dir.join("proxy.sock");
            let proxy_log_path = endpoints.controller_dir.join("proxy.log");
            let routes: Vec<crate::proxy::BrokerRoute> = opts
                .brokers
                .iter()
                .enumerate()
                .map(|(i, b)| crate::proxy::BrokerRoute {
                    prefix: crate::proxy::broker_prefix(i),
                    host: b.host.clone(),
                    header: b.header.clone(),
                    env: b.env.clone(),
                    placeholder: b.placeholder.clone(),
                    tls_ca: None,
                    value: env::var(&b.env).unwrap_or_default(),
                })
                .collect();
            let spawned = crate::proxy::spawn_at(
                &exe,
                &proxy_socket,
                &proxy_log_path,
                &opts.egress_allow,
                &routes,
                |_| Ok(()),
            );
            drop(routes);
            let (proxy_pid, _tcp_port, token) = spawned.map_err(|e| {
                VmCliError::layered(
                    ErrorLayer::Backend,
                    format!("starting host egress proxy: {e}"),
                )
            })?;
            let token = zeroize::Zeroizing::new(token);
            let start_time_ns = capture_start_time_ns(proxy_pid as u32).unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0)
            });
            let proxy_id = HostProcessIdentity {
                pid: proxy_pid as u32,
                start_time_ns,
            };
            let mut sessions = Vec::with_capacity(opts.brokers.len());
            for (i, b) in opts.brokers.iter().enumerate() {
                let prefix = crate::proxy::broker_prefix(i);
                let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
                let Some(placeholder) =
                    crate::proxy::broker_phantom(&token, b.placeholder.as_deref())
                else {
                    terminate_owned_helper_group(&proxy_id, Duration::from_secs(1));
                    cleanup_stale_sockets(&endpoints.instance_dir);
                    return Err(VmCliError::layered(
                        ErrorLayer::Config,
                        format!(
                            "credentials.broker: `{}`'s placeholder does not render",
                            b.env
                        ),
                    ));
                };
                sessions.push(VmBrokerSessionEntry {
                    host: b.host.clone(),
                    env: b.env.clone(),
                    endpoint_env: b.endpoint_env.clone(),
                    placeholder,
                    endpoint,
                });
            }
            (
                Some(proxy_id),
                Some(proxy_log_path),
                sessions,
                Some(proxy_socket),
            )
        };

    let mut started = StartedProcesses::default();
    started.0.extend(proxy_proc.clone());

    let shares = native_share_set(sandbox_name, project_root, &state_paths.root)?;
    let launch = HelperLaunchFileV1 {
        schema: 1,
        kernel: HelperArtifactInput {
            path: kernel_path,
            sha256: kernel_sha,
        },
        initramfs: HelperArtifactInput {
            path: initramfs_path,
            sha256: initramfs_sha,
        },
        runtime: HelperArtifactInput {
            path: runtime_path,
            sha256: runtime_sha,
        },
        workload: match (&workload_path, &workload_sha) {
            (Some(path), Some(sha)) => Some(HelperArtifactInput {
                path: path.clone(),
                sha256: sha.clone(),
            }),
            _ => None,
        },
        data: workspace_disk.clone(),
        state: private_disk.clone(),
        instance_dir: endpoints.instance_dir.clone(),
        proxy_socket: launch_proxy_socket,
        shares: shares.clone(),
        protect: protect.clone(),
        store: prepared.as_ref().map(|_| StoreMode::Run),
        listen: opts.listen.clone(),
        user: Some(opts.user.clone()),
        vcpus: opts.vcpus,
        memory_mib: opts.memory_mib,
    };
    let launch_path = match write_private_launch_record(
        &endpoints.controller_dir,
        &endpoints.instance_dir,
        "launch.json",
        &launch,
    ) {
        Ok(p) => p,
        Err(e) => {
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            return Err(VmCliError::layered(e.layer(), e.to_string()));
        }
    };

    let helper_log = endpoints.controller_dir.join("helper.log");
    let mut limit = ReadyLimit::before_spawn(&helper_log);
    let host_proc = match spawn_detached_helper(
        &helper_path,
        &[OsStr::new("run"), launch_path.as_os_str()],
        &helper_log,
    ) {
        Ok(proc_id) => proc_id,
        Err(e) => {
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            return Err(VmCliError::layered(e.layer(), e.to_string()));
        }
    };

    started.0.push(host_proc.clone());

    let observed_guest_state = loop {
        if !is_owned_helper_alive(&host_proc) {
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            let tail = log_tail(&helper_log, 20);
            return Err(VmCliError::layered(
                ErrorLayer::Backend,
                if tail.is_empty() {
                    "VM helper exited before readiness handshake completed".to_string()
                } else {
                    format!("VM helper exited before readiness:\n{tail}")
                },
            ));
        }
        if let Ok(ctrl_reply) = probe_live_control(&endpoints.control_socket, CONTROL_IO_TIMEOUT)
            && VmKeeperClient::new(&endpoints.keeper_socket, CONTROL_IO_TIMEOUT)
                .query()
                .is_ok()
        {
            break ctrl_reply.guest_state;
        }
        if let Some(phase) = limit.exceeded() {
            terminate_owned_helper_group(&host_proc, Duration::from_secs(1));
            if let Some(proxy_id) = proxy_proc.as_ref() {
                terminate_owned_helper_group(proxy_id, Duration::from_secs(1));
            }
            cleanup_stale_sockets(&endpoints.instance_dir);
            let tail = log_tail(&helper_log, 20);
            return Err(VmCliError::layered(
                ErrorLayer::Keeper,
                if tail.is_empty() {
                    format!(
                        "timed out waiting for VM readiness on {}, while {phase}",
                        endpoints.control_socket.display()
                    )
                } else {
                    format!("timed out waiting for VM readiness, while {phase}:\n{tail}")
                },
            ));
        }
        thread::sleep(Duration::from_millis(50));
    };

    let state = VmStateRecordV1 {
        schema: CONTRACT_SCHEMA_V1,
        runtime_kind: RuntimeKind::Vm {
            target: guest_target,
            adapter: vm_adapter,
        },
        selection_source: decision.selected_by,
        instance_generation: next_generation,
        host_process: Some(host_proc),
        private_disk_id,
        boot_artifact_sha256,
        health: VmHealthBreakdown {
            helper: ComponentHealth::Healthy,
            transport: ComponentHealth::Healthy,
            keeper: ComponentHealth::Healthy,
            environment_fresh: true,
            services: ComponentHealth::Stopped,
        },
        last_stop: None,
    };

    // Where every base name resolves in this guest, as native records it.
    let probe_cwd = shares
        .iter()
        .find(|s| s.role == ShareRole::Workspace)
        .map(|s| s.host_path.clone())
        .unwrap_or_else(|| PathBuf::from(CANONICAL_GUEST_WORKSPACE));
    let (provenance, guest_shell) =
        probe_guest_provenance(&endpoints.keeper_socket, &probe_cwd, provider)?;
    // `post_create` belongs to the create: once, or again when the `up` that
    // owed it did not get past it.
    let post_create = opts.hooks.post_create.as_deref().filter(|_| {
        !restarted
            || existing_vm
                .as_ref()
                .is_some_and(|vm| vm.meta.post_create_pending)
    });
    let hooks: Vec<(&'static str, &str)> = post_create
        .map(|cmd| ("post_create", cmd))
        .into_iter()
        .chain(opts.hooks.post_start.as_deref().map(|c| ("post_start", c)))
        .collect();
    let cli_meta = VmCliMetadata {
        schema: VM_CLI_META_SCHEMA_V1,
        sandbox_name: sandbox_name.to_owned(),
        project_root: project.as_path().to_path_buf(),
        controller_dir: endpoints.controller_dir.clone(),
        instance_dir: endpoints.instance_dir,
        private_disk,
        helper_log,
        ssh_identity_file,
        ssh_known_hosts,
        guest_boot_state: observed_guest_state,
        manifest_path: fs::canonicalize(&manifest_path).unwrap_or(manifest_path),
        vcpus: opts.vcpus,
        memory_mib: opts.memory_mib,
        egress_allow: opts.egress_allow.clone(),
        proxy_process: proxy_proc,
        proxy_log,
        broker_sessions,
        direct_env: resolved_direct_env,
        disclosed_credentials,
        workspace_disk,
        workload_image: workload_path,
        shares,
        provider_env: prepared
            .as_ref()
            .map(|s| crate::vm::prepare_vm::session_provider_env(&s.env))
            .unwrap_or_default(),
        store_disk: prepared.as_ref().map(|s| s.disk.clone()),
        environment: crate::vm::prepare_vm::PreparedProvider::from_name(provider)
            .filter(|_| !bundle_toolchain)
            .map(|p| p.definition().to_owned()),
        provenance: Some(provenance),
        shell: guest_shell,
        trusted_manifest_sha256: opts.trusted_manifest_sha256.clone(),
        protect,
        hooks_pending: !hooks.is_empty(),
        post_create_pending: post_create.is_some(),
        listen: opts.listen.clone(),
        user: Some(opts.user.clone()),
    };

    save_vm_state(&vm_state_path(&endpoints.controller_dir), &state)?;
    save_cli_metadata(&cli_meta_path(&endpoints.controller_dir), &cli_meta)?;
    started.recorded();

    // Recorded before its hooks run, so an interrupted `up` leaves a VM that
    // `down` can find. Sessions are refused until the hooks are done.
    let mut instance = VmCliInstance {
        meta: cli_meta,
        state,
    };
    if !hooks.is_empty() {
        let meta_path = cli_meta_path(&instance.meta.controller_dir);
        // As the native log, this one covers one start.
        let _ = fs::remove_file(hooks_log_path(&instance.meta.controller_dir));
        for (name, cmd) in &hooks {
            println!("devcroft: running hook `{name}`...");
            if let Err(e) = run_guest_hook(&instance, &probe_cwd, name, cmd) {
                down_vm_instance_inner(&instance)?;
                return Err(e);
            }
            if *name == "post_create" {
                instance.meta.post_create_pending = false;
                save_cli_metadata(&meta_path, &instance.meta)?;
            }
        }
        instance.meta.hooks_pending = false;
        save_cli_metadata(&meta_path, &instance.meta)?;
    }

    Ok(VmUpOutcome {
        instance,
        already_up: false,
        restarted,
    })
}

/// Probes live helper, control channel, and guest keeper independently.
pub fn status_vm_instance(sandbox_name: &str) -> Result<VmLiveStatus, VmCliError> {
    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;

    let helper = match &instance.state.host_process {
        Some(id) if is_owned_helper_alive(id) => ComponentHealth::Healthy,
        _ => ComponentHealth::Stopped,
    };

    let (transport, guest_state) =
        match probe_live_control(&instance.control_socket(), CONTROL_IO_TIMEOUT) {
            Ok(reply) => (ComponentHealth::Healthy, Some(reply.guest_state)),
            Err(TransportError::ControlProtocol(_)) if helper == ComponentHealth::Healthy => {
                (ComponentHealth::Unhealthy, None)
            }
            Err(_) => (ComponentHealth::Stopped, None),
        };

    let (keeper, uptime_secs, session_count) =
        match VmKeeperClient::new(instance.keeper_socket(), CONTROL_IO_TIMEOUT).query() {
            Ok(res) => (
                ComponentHealth::Healthy,
                Some(res.uptime_secs),
                Some(res.sessions.len()),
            ),
            Err(_) if helper == ComponentHealth::Healthy => {
                (ComponentHealth::Unhealthy, None, None)
            }
            Err(_) => (ComponentHealth::Stopped, None, None),
        };

    let proxy_alive = if instance.meta.egress_allow.is_empty() {
        None
    } else {
        Some(
            instance
                .meta
                .proxy_process
                .as_ref()
                .is_some_and(is_owned_helper_alive),
        )
    };

    let health = VmHealthBreakdown {
        helper,
        transport,
        keeper,
        environment_fresh: instance.state.health.environment_fresh,
        services: instance.state.health.services,
    };

    Ok(VmLiveStatus {
        instance,
        health,
        uptime_secs,
        session_count,
        guest_state,
        proxy_alive,
    })
}

pub(super) fn down_vm_instance_inner(
    instance: &VmCliInstance,
) -> Result<ShutdownOutcome, VmCliError> {
    let paths = instance.instance_paths();
    let mut state = instance.state.clone();
    let helper_alive = state
        .host_process
        .as_ref()
        .is_some_and(is_owned_helper_alive);

    let mut orderly = false;
    let mut control_reply = None;

    if helper_alive || paths.control_socket.exists() {
        let nonce = random_hex(32);
        if let Ok((_guest_state, reply)) =
            send_live_shutdown(&paths.control_socket, &nonce, SHUTDOWN_WAIT_TIMEOUT)
        {
            orderly = true;
            control_reply = Some(reply);
        }
    }

    if let Some(id) = state.host_process.clone()
        && is_owned_helper_alive(&id)
    {
        if orderly {
            let deadline = Instant::now() + SHUTDOWN_WAIT_TIMEOUT;
            while is_owned_helper_alive(&id) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if is_owned_helper_alive(&id) {
                orderly = false;
                terminate_owned_helper_group(&id, Duration::from_secs(2));
            }
        } else {
            terminate_owned_helper_group(&id, Duration::from_secs(2));
        }
    }

    if let Some(proxy_id) = instance.meta.proxy_process.as_ref()
        && is_owned_helper_alive(proxy_id)
    {
        terminate_owned_helper_group(proxy_id, Duration::from_secs(2));
    }

    let classification = if orderly {
        StopClassification::Orderly
    } else if state.host_process.is_some() {
        StopClassification::ForcedStop
    } else {
        state.last_stop.unwrap_or(StopClassification::Orderly)
    };

    cleanup_stale_sockets(&paths.instance_dir);
    state.last_stop = Some(classification);
    state.host_process = None;
    state.health.helper = ComponentHealth::Stopped;
    state.health.transport = ComponentHealth::Stopped;
    state.health.keeper = ComponentHealth::Stopped;
    state.health.services = ComponentHealth::Stopped;
    save_vm_state(&paths.state_file, &state)?;
    let meta_path = cli_meta_path(&paths.controller_dir);
    if let Some(mut meta) = load_cli_metadata(&meta_path)?
        && meta.proxy_process.is_some()
    {
        meta.proxy_process = None;
        save_cli_metadata(&meta_path, &meta)?;
    }

    Ok(ShutdownOutcome {
        classification,
        private_disk_retained: paths.private_disk.is_file(),
        control_reply,
    })
}

/// Gracefully quiesces and powers off a running VM instance while retaining its
/// private disk for cold restart or rollback export.
pub fn down_vm_instance(sandbox_name: &str) -> Result<ShutdownOutcome, VmCliError> {
    let state_paths = StatePaths::new(sandbox_name)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e.to_string()))?;
    let _lock = acquire_lifecycle_lock(&state_paths.lifecycle_lock)
        .map_err(|e| VmCliError::StateIo(format!("acquiring lifecycle lock: {e}")))?;

    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    let outcome = down_vm_instance_inner(&instance)?;
    // As native `down`: the scratch directory is emptied, and kept.
    crate::runtime::local_temp::clean(&state_paths.root, false)
        .map_err(|e| VmCliError::StateIo(format!("sandbox scratch directory: {e}")))?;
    Ok(outcome)
}

/// Stops (if still running) and removes only the owned directories/files of a VM instance.
pub fn rm_vm_instance(sandbox_name: &str) -> Result<RemovalReport, VmCliError> {
    let state_paths = StatePaths::new(sandbox_name)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e.to_string()))?;
    let _lock = acquire_lifecycle_lock(&state_paths.lifecycle_lock)
        .map_err(|e| VmCliError::StateIo(format!("acquiring lifecycle lock: {e}")))?;

    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    if instance
        .state
        .host_process
        .as_ref()
        .is_some_and(is_owned_helper_alive)
        || instance
            .meta
            .proxy_process
            .as_ref()
            .is_some_and(is_owned_helper_alive)
    {
        down_vm_instance_inner(&instance)?;
    }

    crate::vm::prepare_vm::remove_preparation_leftovers(&instance.instance_paths().controller_dir);
    let project = ProjectIdentity::from_root(&instance.meta.project_root)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let report = crate::vm::lifecycle::remove_owned_instance(
        &instance.instance_paths(),
        sandbox_name,
        &project,
        None,
    )?;

    // As native `rm`: the scratch directory goes, and so does the sandbox's
    // own `.devcroft/<name>` (its HOME), never the project's files. The shared
    // `.devcroft` parent goes only once it is empty.
    crate::runtime::local_temp::clean(&state_paths.root, true)
        .map_err(|e| VmCliError::StateIo(format!("sandbox scratch directory: {e}")))?;
    let artifacts = crate::services::artifact_dir(&instance.meta.project_root, sandbox_name);
    match fs::remove_dir_all(&artifacts) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(VmCliError::StateIo(format!("{}: {e}", artifacts.display()))),
    }
    let _ = fs::remove_dir(
        instance
            .meta
            .project_root
            .join(crate::services::ARTIFACT_DIR),
    );
    if state_paths.root.is_dir() {
        let _ = fs::remove_dir(&state_paths.root);
    }
    Ok(report)
}

/// Returns captured helper/guest logs for a VM instance.
pub fn logs_vm_instance(
    sandbox_name: &str,
    tail_lines: Option<usize>,
) -> Result<String, VmCliError> {
    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    let mut contents = fs::read_to_string(&instance.meta.helper_log)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", instance.meta.helper_log.display())))?;
    if let Ok(hooks) = fs::read(hooks_log_path(&instance.meta.controller_dir)) {
        contents.push_str("\n--- hooks ---\n");
        contents.push_str(&String::from_utf8_lossy(&hooks));
    }
    if let Some(proxy_log) = &instance.meta.proxy_log
        && let Ok(proxy_contents) = fs::read_to_string(proxy_log)
    {
        contents.push_str("\n--- egress proxy ---\n");
        contents.push_str(&proxy_contents);
    }
    match tail_lines {
        None => Ok(contents),
        Some(n) => {
            let lines: Vec<&str> = contents.lines().collect();
            let start = lines.len().saturating_sub(n);
            let mut out = lines[start..].join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            Ok(out)
        }
    }
}

/// Exports the retained private disk of a stopped VM instance with SHA-256 verification.
pub fn export_vm_disk(sandbox_name: &str, destination: &Path) -> Result<u64, VmCliError> {
    let instance = load_vm_instance(sandbox_name)?.ok_or_else(|| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("VM sandbox '{sandbox_name}' not found"),
        )
    })?;
    let abs_dest = if destination.is_absolute() {
        destination.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| VmCliError::StateIo(e.to_string()))?
            .join(destination)
    };
    Ok(export_retained_vm_disk(
        &instance.instance_paths(),
        &abs_dest,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boot_limit_starts_when_the_helper_has_verified_its_inputs() {
        let log = std::env::temp_dir().join(format!("dc-vm-ready-{}", std::process::id()));
        let event = format!("{{{HELPER_BOOT_EVENT}}}\n");
        // An earlier boot's event is not this one's.
        fs::write(&log, &event).unwrap();
        let mut limit = ReadyLimit::before_spawn(&log);
        assert_eq!(limit.exceeded(), None);
        assert!(!limit.booting);
        limit.deadline = Instant::now();
        assert_eq!(limit.exceeded(), Some("verifying the boot artifacts"));

        // Slow verification takes nothing from the boot.
        fs::write(&log, format!("{event}{event}")).unwrap();
        assert_eq!(limit.exceeded(), None);
        assert!(limit.booting && limit.deadline > Instant::now() + BOOT_TIMEOUT / 2);
        limit.deadline = Instant::now();
        assert_eq!(limit.exceeded(), Some("booting"));
        fs::remove_file(log).unwrap();
    }

    #[test]
    fn an_up_that_fails_stops_what_it_started_and_a_recorded_one_does_not() {
        let dir = std::env::temp_dir().join(format!("dc-vm-started-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sleeper = || {
            spawn_detached_helper(
                Path::new("/bin/sleep"),
                &[OsStr::new("30")],
                &dir.join("log"),
            )
            .unwrap()
        };
        let (failed, recorded) = (sleeper(), sleeper());
        assert!(is_owned_helper_alive(&failed));
        drop(StartedProcesses(vec![failed.clone()]));
        assert!(!is_owned_helper_alive(&failed));

        let mut started = StartedProcesses(vec![recorded.clone()]);
        started.recorded();
        drop(started);
        assert!(is_owned_helper_alive(&recorded));
        terminate_owned_helper_group(&recorded, Duration::from_secs(1));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn guest_resolutions_are_classified_as_native_classifies_them() {
        let raw = "sh\tPATH\t/nix/store/abc-bash/bin/sh\t/nix/store/abc-bash/bin/bash\n\
                   ls\tPATH\t/runtime/ls\t/guest-runtime\n\
                   grep\tPATH\t\t\n\
                   nc\t/bin/nc\t/bin/nc\t/bin/busybox";
        let raw = format!("{raw}\njq\tPATH\t/shims/jq\t/nix/artifacts/mise/data/jq");
        let records = parse_provenance(&raw, "mise");
        let shown: Vec<_> = records
            .entries
            .iter()
            .map(|e| e.provenance.to_string())
            .collect();
        assert_eq!(
            shown,
            [
                "closure:/nix/store/abc-bash/bin/bash".to_owned(),
                format!("runtime:gen-{}:/runtime/ls", crate::runtime::GENERATION),
                "absent (not present)".to_owned(),
                "image:/bin/busybox".to_owned(),
                // An artifact provider's own install, never a closure.
                "provider:mise:/nix/artifacts/mise/data/jq".to_owned(),
            ]
        );
        assert_eq!(
            provenance_summary(&records),
            "1 absent, 1 closure, 1 provider, 1 runtime"
        );
        // Every base name is probed by name and at each absolute path.
        let script = provenance_probe_script();
        for name in crate::runtime::BASE_NAMES {
            assert!(script.contains(&format!(" {name} {BY_NAME} ")), "{name}");
        }
        assert!(script.contains("/usr/bin/env"));
    }
}
