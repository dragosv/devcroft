//! What `policy`, `why`, `status` and `ssh-config` print for a VM instance.

use super::*;

/// Whether `shell` is the guest's copy of devcroft's own, the environment
/// having none.
pub fn is_runtime_shell(shell: &str) -> bool {
    Path::new(shell).starts_with("/runtime")
}

/// One line per provenance kind, for `up` and `status`.
pub fn provenance_summary(record: &Record) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for e in record.entries.iter().filter(|e| e.lookup == BY_NAME) {
        *counts.entry(e.provenance.kind()).or_default() += 1;
    }
    counts
        .iter()
        .map(|(k, n)| format!("{n} {k}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Upserts a per-VM managed SSH block in `~/.ssh/config`, preserving user rules
/// and the native `Host *.devcroft` wildcard block.
pub fn write_vm_ssh_config_section(
    config_path: &Path,
    sandbox_name: &str,
    block: &str,
) -> io::Result<()> {
    let begin = format!("# >>> devcroft-vm {sandbox_name} — do not edit >>>");
    let end = format!("# <<< devcroft-vm {sandbox_name} — do not edit <<<");
    let existing = fs::read_to_string(config_path).unwrap_or_default();
    let wrapped = format!("{begin}\n{block}{end}\n");

    let updated = match (existing.find(&begin), existing.find(&end)) {
        (Some(start), Some(stop)) if start < stop => {
            let stop = stop + end.len();
            let mut out = String::with_capacity(existing.len() + wrapped.len());
            out.push_str(&existing[..start]);
            out.push_str(&wrapped);
            let rest = existing[stop..]
                .strip_prefix('\n')
                .unwrap_or(&existing[stop..]);
            out.push_str(rest);
            out
        }
        _ => {
            let mut out = existing;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&wrapped);
            out
        }
    };

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(config_path, updated)?;
    fs::set_permissions(config_path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Renders the VM runtime authority, egress routes, and credential brokering
/// plan for `devcroft policy --render --runtime vm` without exposing any secret values.
#[allow(clippy::too_many_arguments)]
pub fn render_vm_policy_plan(
    sandbox_name: &str,
    project_root: &Path,
    network_default_allow: bool,
    egress_allow: &[String],
    env_forward: &[String],
    brokers: &[BrokerDecl],
    direct_credentials: &[String],
    vcpus: u8,
    memory_mib: u32,
    trusted: bool,
    policy: &crate::policy::CompiledPolicy,
    user: &str,
) -> Result<String, VmCliError> {
    if network_default_allow {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "VM sandboxes do not allow unrestricted `network.default = \"allow\"`; use `network.default = \"deny\"` with explicit `network.allow` hosts via the host egress proxy",
        ));
    }
    validate_vm_egress_allow(egress_allow)?;
    check_vm_listen(&GuestListen::from_policy(policy), egress_allow)?;
    let plan = plan_vm_authority(
        project_root,
        egress_allow,
        env_forward,
        direct_credentials,
        vcpus,
        memory_mib,
    )?;
    let compiled = &plan.compiled;
    let budgets = compiled.budgets.clone();
    let egress_allow = &plan.granted_egress[..];

    let existing = load_vm_instance(sandbox_name)?;
    let generation = existing
        .as_ref()
        .map_or(1, |inst| inst.state.instance_generation);
    let boot_sha = existing.as_ref().map_or_else(
        || "pending".to_owned(),
        |inst| inst.state.boot_artifact_sha256.clone(),
    );
    let mut preview_disks = vec![
        DiskAttachment {
            id: "runtime".to_owned(),
            path: "<bundle>/runtime.img".to_owned(),
            read_only: true,
            sha256: None,
        },
        DiskAttachment {
            id: format!("vm-state-{sandbox_name}"),
            path: format!("~/.local/share/devcroft/{sandbox_name}/vm-inst/state.img"),
            read_only: false,
            sha256: None,
        },
    ];
    if let Some(inst) = existing.as_ref() {
        if let Some(w) = &inst.meta.workload_image {
            preview_disks.push(DiskAttachment {
                id: "workload".to_owned(),
                path: w.display().to_string(),
                read_only: true,
                sha256: None,
            });
        }
        if let Some(ws) = &inst.meta.workspace_disk {
            preview_disks.push(DiskAttachment {
                id: "workspace".to_owned(),
                path: ws.display().to_string(),
                read_only: false,
                sha256: None,
            });
        }
    }
    let launch_preview = LaunchRecordV1 {
        schema: CONTRACT_SCHEMA_V1,
        instance_generation: generation,
        target: GuestTarget::LinuxArm64,
        adapter: VmAdapter::Libkrun,
        phase: GuestPhase::Runtime,
        boot_artifact_sha256: boot_sha,
        required_capabilities: vec!["com.apple.security.hypervisor".to_owned()],
        disks: preview_disks,
        channels: HostChannels {
            control_socket: "control.sock (vsock:1024)".to_owned(),
            keeper_socket: "keeper.sock (vsock:1025)".to_owned(),
            ssh_socket: "ssh.sock (vsock:1026)".to_owned(),
            proxy_socket: (!egress_allow.is_empty())
                .then(|| "proxy.sock (vsock:1027 -> 127.0.0.1:18080)".to_owned()),
            allow_nic: false,
            allow_tsi: false,
        },
        resources: budgets,
    };

    let mut out = compiled.render_plan(&launch_preview);
    let _ = writeln!(
        out,
        "  definition: devcroft.toml sha256={}",
        plan.definition_sha256
    );
    for p in expected_protections(sandbox_name, project_root, trusted)? {
        let what = match p.access {
            ProtectedAccess::None => "hidden",
            ProtectedAccess::ReadOnly => "read-only",
        };
        let _ = writeln!(out, "  {what}: {} (origin: baseline)", p.path.display());
    }
    let _ = writeln!(
        out,
        "  identity: {user} (uid {id}, gid {id}) in the guest; files in the shared directories are yours on the host",
        id = crate::identity::INSIDE_ID
    );
    for file in GUEST_IDENTITY_FILES {
        let _ = writeln!(out, "  guest-file: {file} (read; origin: identity)");
    }
    for port in &policy.network_ports {
        let _ = writeln!(
            out,
            "  listen-port: {} (guest loopback; origin: {})",
            port.value, port.origin
        );
    }
    if policy.network_loopback_any {
        let _ = writeln!(
            out,
            "  listen-port: any (guest loopback; origin: manifest:network.loopback)"
        );
    }
    for name in &plan.granted_forward {
        let _ = writeln!(out, "  env-forward: {name} (origin: user:grant)");
    }
    for name in &plan.refused_forward {
        let _ = writeln!(
            out,
            "  env-forward: {name} (origin: project:request, not granted; refused)"
        );
    }
    if let Some(refusal) = plan.refusal() {
        let _ = writeln!(out, "  refused: {refusal}");
    }
    if egress_allow.is_empty() {
        let _ = writeln!(out, "  egress-proxy: offline (network.allow is empty)");
    } else {
        let _ = writeln!(
            out,
            "  egress-proxy: guest 127.0.0.1:{VM_GUEST_EGRESS_PROXY_PORT} -> vsock:1027 -> host proxy.sock -> nono-proxy (allow: {})",
            egress_allow.join(", ")
        );
    }
    for (i, b) in brokers.iter().enumerate() {
        let prefix = crate::proxy::broker_prefix(i);
        let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
        let _ = writeln!(
            out,
            "  broker: {} -> {endpoint} (host {}, header {})",
            b.env, b.host, b.header
        );
    }
    for name in direct_credentials {
        let _ = writeln!(out, "  credential-clear-env: {name}");
    }
    if let Some(inst) = existing.as_ref()
        && let Some(record) = &inst.meta.provenance
    {
        crate::policy::render_base_runtime(
            &mut out,
            record,
            "resolve in the guest",
            inst.meta.shell.as_deref(),
        );
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmWhyVerdict {
    pub allowed: bool,
    pub detail: String,
}

pub fn explain_vm_why_host(
    network_default_allow: bool,
    plan: &VmAuthorityPlan,
    requested_egress: &[String],
    brokers: &[BrokerDecl],
    host: &str,
    provisioning: bool,
) -> VmWhyVerdict {
    let egress_allow = &plan.granted_egress[..];
    if network_default_allow {
        return VmWhyVerdict {
            allowed: false,
            detail: "VM mode refuses `network.default = \"allow\"`; declare explicit hosts under `network.allow`".to_owned(),
        };
    }
    let normalized = host.trim().trim_end_matches('.');
    if normalized.eq_ignore_ascii_case("localhost")
        || normalized.to_ascii_lowercase().ends_with(".localhost")
    {
        return VmWhyVerdict {
            allowed: false,
            detail: "denied: localhost destinations are refused by VM egress policy".to_owned(),
        };
    }
    if let Ok(ip) = normalized.parse::<IpAddr>()
        && is_forbidden_private_or_local_ip(ip)
    {
        return VmWhyVerdict {
            allowed: false,
            detail: format!("denied: private or local IP `{ip}` is refused by VM egress policy"),
        };
    }
    if provisioning {
        return VmWhyVerdict {
            allowed: false,
            detail: "denied: VM mode runs no provisioning phase yet, so [provisioning.network].allow grants nothing".to_owned(),
        };
    }
    let filter = nono::HostFilter::new_strict(egress_allow);
    if !filter.check_host(host, &[]).is_allowed() {
        let requested = nono::HostFilter::new_strict(requested_egress)
            .check_host(host, &[])
            .is_allowed();
        return VmWhyVerdict {
            allowed: false,
            detail: if requested {
                "denied: requested by this project's [network].allow but not granted for VM mode; accept it with `devcroft runtime grant`".to_owned()
            } else {
                "denied: not in VM [network].allow".to_owned()
            },
        };
    }
    if !provisioning
        && let Some((idx, _)) = brokers
            .iter()
            .enumerate()
            .find(|(_, b)| b.host.eq_ignore_ascii_case(normalized))
    {
        let prefix = crate::proxy::broker_prefix(idx);
        let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
        return VmWhyVerdict {
            allowed: true,
            detail: format!(
                "allowed via host egress proxy broker route {endpoint} (raw CONNECT refused; credential injected by host proxy)"
            ),
        };
    }
    VmWhyVerdict {
        allowed: true,
        detail: format!(
            "allowed via host egress proxy (guest 127.0.0.1:{VM_GUEST_EGRESS_PROXY_PORT} -> vsock:1027 -> nono-proxy)"
        ),
    }
}

pub fn explain_vm_why_env(
    plan: &VmAuthorityPlan,
    env_vars: &BTreeMap<String, String>,
    brokers: &[BrokerDecl],
    direct_credentials: &[String],
    name: &str,
) -> VmWhyVerdict {
    let egress_allow = &plan.granted_egress[..];
    for (idx, b) in brokers.iter().enumerate() {
        if b.env == name {
            return VmWhyVerdict {
                allowed: true,
                detail: format!(
                    "injected per session as a placeholder by [[credentials.broker]] for {} (real secret stays on host proxy)",
                    b.host
                ),
            };
        }
        if b.endpoint_env == name {
            let prefix = crate::proxy::broker_prefix(idx);
            let endpoint = crate::proxy::broker_endpoint(VM_GUEST_EGRESS_PROXY_PORT, &prefix);
            return VmWhyVerdict {
                allowed: true,
                detail: format!("set per session to {endpoint} by [[credentials.broker]]"),
            };
        }
    }
    if !egress_allow.is_empty()
        && matches!(
            name,
            "HTTP_PROXY" | "http_proxy" | "HTTPS_PROXY" | "https_proxy" | "NO_PROXY" | "no_proxy"
        )
    {
        return VmWhyVerdict {
            allowed: true,
            detail: format!(
                "set per session for guest loopback egress proxy relay (127.0.0.1:{VM_GUEST_EGRESS_PROXY_PORT})"
            ),
        };
    }
    if direct_credentials.iter().any(|c| c == name) {
        return VmWhyVerdict {
            allowed: true,
            detail: "delivered in clear per session from user `[credentials] env`".to_owned(),
        };
    }
    if plan.granted_forward.iter().any(|f| f == name) {
        return VmWhyVerdict {
            allowed: true,
            detail: "forwarded per session from the host shell: requested by `[env] forward`, granted by you for VM mode".to_owned(),
        };
    }
    if plan.refused_forward.iter().any(|f| f == name) {
        return VmWhyVerdict {
            allowed: false,
            detail: "denied: requested by this project's `[env] forward` but not granted for VM mode; accept it with `devcroft runtime grant`".to_owned(),
        };
    }
    if env_vars.contains_key(name) {
        return VmWhyVerdict {
            allowed: true,
            detail: "set per session from manifest `[env.vars]` literal".to_owned(),
        };
    }
    VmWhyVerdict {
        allowed: false,
        detail: "absent: VM sessions do not inherit ambient host environment variables".to_owned(),
    }
}

/// What the guest keeper writes to name the sandbox's user: guest files, which
/// say nothing of the host's files at the same paths.
pub(super) const GUEST_IDENTITY_FILES: [&str; 3] = ["/etc/passwd", "/etc/group", "/etc/hosts"];

pub fn explain_vm_why_path(
    shares: &[HelperShare],
    protect: &[HelperProtection],
    path: &str,
    op: &str,
) -> VmWhyVerdict {
    let asked = Path::new(path);
    if GUEST_IDENTITY_FILES.iter().any(|f| Path::new(f) == asked) {
        let allowed = op == "read";
        return VmWhyVerdict {
            allowed,
            detail: format!(
                "{} ({op}): {path} is the guest's own read-only file, naming only the sandbox's user and loopback (origin: identity); the host's {path} is unreachable",
                if allowed { "allowed" } else { "denied" }
            ),
        };
    }
    // A path that doesn't exist yet still has a real parent.
    let resolved = fs::canonicalize(asked).unwrap_or_else(|_| {
        match (
            asked.parent().and_then(|p| fs::canonicalize(p).ok()),
            asked.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => asked.to_path_buf(),
        }
    });
    if let Some(p) = protect.iter().find(|p| {
        resolved.starts_with(&p.path) && (p.access == ProtectedAccess::None || op != "read")
    }) {
        return VmWhyVerdict {
            allowed: false,
            detail: match p.access {
                ProtectedAccess::None => format!(
                    "denied ({op}): {} is hidden from the sandbox, as a native sandbox hides it",
                    p.path.display()
                ),
                ProtectedAccess::ReadOnly => format!(
                    "denied ({op}): {} is read-only in an untrusted checkout, because Git on the host executes what it names; run `devcroft trust` to approve",
                    p.path.display()
                ),
            },
        };
    }
    let listed = shares
        .iter()
        .map(|s| s.host_path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(share) = shares.iter().find(|s| resolved.starts_with(&s.host_path)) {
        let role = match share.role {
            ShareRole::Workspace => "the project",
            ShareRole::Home => "the sandbox's HOME",
            ShareRole::Temp => "the sandbox's scratch directory",
        };
        return VmWhyVerdict {
            allowed: true,
            detail: format!(
                "allowed ({op}): inside {role}, shared into the guest through virtio-fs at {}, as a native sandbox can {op} it",
                share.host_path.display()
            ),
        };
    }
    VmWhyVerdict {
        allowed: false,
        detail: format!(
            "denied ({op}): VM mode shares only {listed} through virtio-fs; `{path}` is outside them and unreachable from the guest"
        ),
    }
}
