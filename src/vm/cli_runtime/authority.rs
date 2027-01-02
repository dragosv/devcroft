//! What an instance may reach and is given: egress, brokers, credentials and
//! forwarded values.

use super::*;

/// Returns the per-session environment variables injected into VM `exec` /
/// `shell` sessions (`[env.vars]`, `[env.forward]`, `[credentials] env`, plus
/// the loopback proxy URLs and brokered credential placeholders/endpoints when
/// the host egress proxy is active).
pub fn vm_session_env(instance: &VmCliInstance) -> BTreeMap<String, String> {
    // The provider's environment is the guest keeper's own (it adopts what
    // preparation captured), so sessions inherit it, PATH included.
    let mut env = instance.meta.direct_env.clone();
    if !instance.meta.egress_allow.is_empty() && instance.meta.proxy_process.is_some() {
        for (k, v) in crate::proxy::client_env(VM_GUEST_EGRESS_PROXY_PORT, "") {
            env.insert(k, v);
        }
        for b in &instance.meta.broker_sessions {
            env.insert(b.endpoint_env.clone(), b.endpoint.clone());
            env.insert(b.env.clone(), b.placeholder.clone());
        }
    }
    env
}

/// The guest's egress relay holds one port, so a project can't declare it too.
pub(super) fn check_vm_listen(
    listen: &GuestListen,
    egress_allow: &[String],
) -> Result<(), VmCliError> {
    if !egress_allow.is_empty() && listen.ports.contains(&VM_GUEST_EGRESS_PROXY_PORT) {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "network.ports: {VM_GUEST_EGRESS_PROXY_PORT} is the VM's own egress proxy port; declare another port, or use `--runtime process`"
            ),
        ));
    }
    Ok(())
}

pub(in crate::vm) fn validate_vm_egress_allow(allow: &[String]) -> Result<(), VmCliError> {
    for entry in allow {
        let trimmed = entry.trim();
        let host = trimmed.trim_end_matches('.');
        if host.eq_ignore_ascii_case("localhost")
            || host.to_ascii_lowercase().ends_with(".localhost")
        {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!("network.allow entry `{entry}` targets localhost, which VM egress refuses"),
            ));
        }
        if let Ok(ip) = host.parse::<IpAddr>()
            && is_forbidden_private_or_local_ip(ip)
        {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "network.allow entry `{entry}` targets a private or local IP (`{ip}`), which VM egress refuses"
                ),
            ));
        }
    }
    Ok(())
}

pub(super) fn check_vm_brokers(opts: &VmUpOptions) -> Result<(), VmCliError> {
    if opts.brokers.is_empty() {
        return Ok(());
    }
    let filter = nono::HostFilter::new_strict(&opts.egress_allow);
    for b in &opts.brokers {
        let key = format!("credentials.broker (`{}`)", b.env);
        if !filter.check_host(&b.host, &[]).is_allowed() {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "{key}: `{}` is not in this project's `network.allow`; brokering grants no egress of its own, so add the host there",
                    b.host
                ),
            ));
        }
        for name in [&b.env, &b.endpoint_env] {
            if opts.direct_env_vars.contains_key(name) {
                return Err(VmCliError::layered(
                    ErrorLayer::Config,
                    format!(
                        "{key}: `{name}` is also set by this project's `[env.vars]`; remove it from whichever you did not mean"
                    ),
                ));
            }
        }
        if env::var_os(&b.env).is_none() {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "{key}: `{}` is not set in this shell, and the proxy reads the real value from it; set it, or remove the entry from your user configuration",
                    b.env
                ),
            ));
        }
    }
    Ok(())
}

/// The one compiled authority a VM instance gets, and what the project asked
/// for that no user grant covers. `up --runtime vm`, `policy --render` and `why` all
/// read this, so what is shown is what is enforced.
#[derive(Debug, Clone)]
pub struct VmAuthorityPlan {
    pub compiled: CompiledVmAuthority,
    pub definition_sha256: String,
    pub granted_egress: Vec<String>,
    pub granted_forward: Vec<String>,
    pub refused_forward: Vec<String>,
}

impl VmAuthorityPlan {
    pub fn refused_egress(&self) -> &[String] {
        &self.compiled.refused_runtime_egress
    }

    /// The refusal `up --runtime vm` prints when anything requested is not granted.
    pub fn refusal(&self) -> Option<String> {
        if self.refused_egress().is_empty() && self.refused_forward.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !self.refused_egress().is_empty() {
            parts.push(format!(
                "network.allow hosts {}",
                self.refused_egress().join(", ")
            ));
        }
        if !self.refused_forward.is_empty() {
            parts.push(format!(
                "[env] forward names {}",
                self.refused_forward.join(", ")
            ));
        }
        Some(format!(
            "this project requests {} that you have not granted for VM mode; review them with `devcroft policy --render --runtime vm` and accept them with `devcroft runtime grant`",
            parts.join(" and ")
        ))
    }
}

/// SHA-256 of the project's `devcroft.toml`, the revision a VM grant binds to.
pub fn project_definition_sha256(project_root: &Path) -> Result<String, VmCliError> {
    let path = crate::config::discover(project_root).map_err(|_| {
        VmCliError::layered(
            ErrorLayer::Config,
            format!("no devcroft.toml found from {}", project_root.display()),
        )
    })?;
    let bytes = fs::read(&path)
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, format!("{}: {e}", path.display())))?;
    Ok(crate::vm::sha256::sha256_hex(&bytes))
}

/// Compile the VM authority from the project's requests and the user's grants.
pub fn plan_vm_authority(
    project_root: &Path,
    egress_allow: &[String],
    env_forward: &[String],
    direct_credentials: &[String],
    vcpus: u8,
    memory_mib: u32,
) -> Result<VmAuthorityPlan, VmCliError> {
    let store =
        RuntimeGrantStore::load().map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    plan_vm_authority_with(
        &store,
        project_root,
        egress_allow,
        env_forward,
        direct_credentials,
        vcpus,
        memory_mib,
    )
}

pub(super) fn plan_vm_authority_with(
    store: &RuntimeGrantStore,
    project_root: &Path,
    egress_allow: &[String],
    env_forward: &[String],
    direct_credentials: &[String],
    vcpus: u8,
    memory_mib: u32,
) -> Result<VmAuthorityPlan, VmCliError> {
    let project = ProjectIdentity::from_root(project_root)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    let definition_sha256 = project_definition_sha256(project_root)?;
    let access = store.vm_access(&project, &definition_sha256);
    let req = ProjectAuthorityRequest {
        runtime_egress: egress_allow.to_vec(),
        requested_credentials: direct_credentials.to_vec(),
        ..ProjectAuthorityRequest::default()
    };
    // `[credentials] env` lives in the user's own configuration, so naming a
    // variable there is the user's authorization for it.
    let grants = UserAuthorityGrants {
        project_root: project.as_path().to_path_buf(),
        definition_sha256: definition_sha256.clone(),
        // Preparation reaches the exploration profile's registries (a nix
        // project's preparation VM uses exactly these); no setup phase runs.
        preparation_egress: None,
        setup_egress: Some(Vec::new()),
        runtime_egress: Some(access.egress.clone()),
        authorized_credentials: direct_credentials.to_vec(),
    };
    let budgets = ResourceBudgets {
        vcpus: u32::from(vcpus),
        guest_memory_mib: memory_mib,
        writable_disk_mib: 64,
        log_bytes_cap: 1024 * 1024,
        readiness_timeout_secs: 30,
    };
    let mut compiled = compile_effective_authority(
        &req,
        Some(&grants),
        &ExplorationProfileV1::default_profile(),
        &budgets,
        false,
        current_host_platform(),
    )
    .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    // What the preparation VM of a mise or pixi project also reaches. A lock
    // that can't be read adds nothing here, and `up` refuses it by name.
    let provider = fs::read_to_string(project_root.join("devcroft.toml"))
        .ok()
        .and_then(|text| crate::config::parse(&text).ok())
        .map(|(manifest, _)| manifest.env.provider);
    for host in provider
        .and_then(|p| crate::vm::prepare_vm::lock_egress(&p, project_root).ok())
        .unwrap_or_default()
    {
        if !compiled.preparation_egress.iter().any(|g| g.host == host) {
            compiled
                .preparation_egress
                .push(crate::vm::authority::EffectiveEgressGrant {
                    host,
                    origin: crate::vm::authority::AuthorityOrigin::ProviderLock,
                });
        }
    }
    // Keep the manifest's spelling and order for the proxy allowlist.
    let granted_egress = egress_allow
        .iter()
        .filter(|h| {
            compiled
                .runtime_egress
                .iter()
                .any(|g| g.host == h.to_ascii_lowercase())
        })
        .cloned()
        .collect();
    let (granted_forward, refused_forward) = env_forward
        .iter()
        .cloned()
        .partition(|name| access.forward.contains(name));
    Ok(VmAuthorityPlan {
        compiled,
        definition_sha256,
        granted_egress,
        granted_forward,
        refused_forward,
    })
}

pub(super) fn validate_and_resolve_direct_env(
    opts: &VmUpOptions,
    granted_forward: &[String],
) -> Result<(BTreeMap<String, String>, Vec<String>), VmCliError> {
    for name in &opts.direct_credentials {
        if opts.direct_env_vars.contains_key(name) {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "`{name}` is requested by your `[credentials] env` and also set by this project's `[env.vars]`"
                ),
            ));
        }
        if env::var_os(name).is_none() {
            return Err(VmCliError::layered(
                ErrorLayer::Config,
                format!(
                    "`{name}` is requested by your `[credentials] env` but is not set in this shell; set it, or remove it from your user configuration"
                ),
            ));
        }
    }
    let mut resolved = opts.direct_env_vars.clone();
    let mut disclosed = Vec::new();
    for name in granted_forward {
        if let Ok(val) = env::var(name) {
            resolved.insert(name.clone(), val);
            disclosed.push(name.clone());
        }
    }
    for name in &opts.direct_credentials {
        resolved.insert(name.clone(), env::var(name).unwrap_or_default());
        disclosed.push(name.clone());
    }
    Ok((resolved, disclosed))
}

pub(super) fn brokers_match_session(
    recorded: &[VmBrokerSessionEntry],
    configured: &[BrokerDecl],
) -> bool {
    recorded.len() == configured.len()
        && recorded
            .iter()
            .zip(configured.iter())
            .all(|(r, c)| r.host == c.host && r.env == c.env && r.endpoint_env == c.endpoint_env)
}

/// Formats current UNIX epoch seconds as a deterministic timestamp string for grants.
pub fn current_grant_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}
