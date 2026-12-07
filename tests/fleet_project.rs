//! `fleet::project::prepare`: what `up` resolves for a sandbox, resolved
//! for one agent's workspace, through the provider injection seam.

#![cfg(target_os = "linux")]

use devcroft::fleet::cgroup::Limits;
use devcroft::fleet::project::{PrepareError, prepare};
use devcroft::provider::{
    ProviderEntry, ProviderError, Resolution, RestartPolicy, ServiceDecl, ServiceSupport, Shutdown,
    Tier,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A closure-tier stand-in whose closure is the host's `/usr` (merged `/usr`
/// makes that `sh` and the loader). Records the directory it was asked to
/// resolve for.
struct HostUsr {
    services: Vec<ServiceDecl>,
    resolved_for: Mutex<Option<PathBuf>>,
}

impl HostUsr {
    fn new() -> HostUsr {
        HostUsr {
            services: Vec::new(),
            resolved_for: Mutex::new(None),
        }
    }
}

impl ProviderEntry for HostUsr {
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError> {
        *self.resolved_for.lock().unwrap() = Some(project_root.to_path_buf());
        Ok(Resolution {
            env: [("PATH".to_owned(), "/usr/bin".to_owned())].into(),
            unset: Vec::new(),
            read_only_grants: vec!["/usr".to_owned()],
            activation_script: Some("echo activated > activation-ran".to_owned()),
            services: if self.services.is_empty() {
                ServiceSupport::Unsupported
            } else {
                ServiceSupport::Declared(self.services.clone())
            },
            ran_activation_hook: false,
        })
    }
    fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
        Ok(String::new())
    }
    fn tier(&self) -> Tier {
        Tier::Closure
    }
    fn static_name(&self) -> &'static str {
        "nix"
    }
}

fn manifest(extra: &str) -> devcroft::config::Manifest {
    let text = format!(
        "[sandbox]\nname = \"fleet-project\"\n\n[env]\nprovider = \"nix\"\n\n\
         [hooks]\npost_create = \"echo created\"\npost_start = \"echo started\"\n{extra}"
    );
    devcroft::config::parse(&text).unwrap().0
}

/// A real directory: `prepare` writes the agent's runtime into it.
fn workspace(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("fleet-project-{tag}{n}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_devcroft"))
}

#[test]
fn an_agent_gets_ups_plan_shell_and_hooks_for_its_own_workspace() {
    let provider = HostUsr::new();
    let workspace = &*workspace("ws");
    let launch = prepare(
        &provider,
        &manifest(""),
        workspace,
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap();

    // Resolved against the agent's workspace, not some other root.
    assert_eq!(
        provider.resolved_for.lock().unwrap().as_deref(),
        Some(workspace)
    );
    // The provider's grant and the keeper binary are both in the plan, as
    // `up` compiles them — the binary itself, not its directory.
    assert!(launch.plan.filesystem_read.iter().any(|g| g == "/usr"));
    let exe = exe().to_string_lossy().into_owned();
    assert!(
        launch.plan.filesystem_read.contains(&exe),
        "{:?}",
        launch.plan.filesystem_read
    );
    // The shell comes from inside the provider's grant.
    assert!(
        launch.shell.starts_with("/usr"),
        "{}",
        launch.shell.display()
    );
    // `up`'s hook order: activation prepares what post_create relies on.
    let names: Vec<_> = launch.hooks.iter().map(|(n, _)| *n).collect();
    assert_eq!(names, ["activation", "post_create", "post_start"]);
    assert_eq!(launch.workspace, workspace);
}

#[test]
fn egress_is_network_allow_through_a_proxy_and_never_unfiltered() {
    // `network.allow` becomes the agent's proxy allowlist.
    let launch = prepare(
        &HostUsr::new(),
        &manifest("[network]\nallow = [\"crates.io\"]\n"),
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap();
    assert_eq!(launch.egress_allow, ["crates.io"]);

    // Unfiltered egress would need a route out, and the route-less
    // namespace is the boundary: refused by name.
    let err = prepare(
        &HostUsr::new(),
        &manifest("[network]\ndefault = \"allow\"\n"),
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap_err();
    assert!(matches!(err, PrepareError::Config(_)), "{err}");
    assert!(err.to_string().contains("network.default"), "{err}");

    // Listener ports are inside the agent's own namespace, so they are fine.
    prepare(
        &HostUsr::new(),
        &manifest("[network]\nports = [5432]\n"),
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap();
}

#[test]
fn services_without_a_supervisor_in_the_environment_are_refused_by_name() {
    let mut provider = HostUsr::new();
    provider.services = vec![ServiceDecl {
        name: "postgres".into(),
        command: "postgres".into(),
        vars: Default::default(),
        is_daemon: false,
        working_dir: None,
        depends_on: Vec::new(),
        restart: RestartPolicy::Never,
        shutdown: Shutdown::Default,
        readiness: None,
    }];
    let workspace = std::env::temp_dir().join(format!("fleet-project-svc-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();
    let err = prepare(
        &provider,
        &manifest(""),
        &workspace,
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap_err();
    let _ = std::fs::remove_dir_all(&workspace);
    // Services now run per agent, so what is refused is an environment that
    // cannot run them: at layer provider, with the fix named.
    assert!(matches!(err, PrepareError::Provider(_)), "{err}");
    assert!(err.to_string().contains("process-compose"), "{err}");
}

/// 5.8: a port declared for a service the environment does not declare is a
/// typo, and fails as one: at layer config, naming it and what exists,
/// before anything starts. A service that exists and then fails is a
/// different outcome (`ServicesOutcome::Failed`, in `tests/fleet_commands.rs`).
#[test]
fn a_port_for_a_service_that_does_not_exist_fails_naming_it() {
    let mut provider = HostUsr::new();
    provider.services = vec![ServiceDecl {
        name: "api".into(),
        command: "true".into(),
        vars: Default::default(),
        is_daemon: false,
        working_dir: None,
        depends_on: Vec::new(),
        restart: RestartPolicy::Never,
        shutdown: Shutdown::Default,
        readiness: None,
    }];
    let err = prepare(
        &provider,
        &manifest("[network.services.apl]\nport = 8710\n"),
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap_err();
    assert!(matches!(err, PrepareError::Config(_)), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("'apl'") && msg.contains("declares: api"),
        "{msg}"
    );
}

/// An agent gets the manifest's environment as a sandbox does: `[env.vars]`
/// over the provider's, then `[env] forward` from the invoking shell. The
/// first version passed the provider's environment alone, so an agent
/// started from the same manifest silently lacked both.
#[test]
fn an_agent_gets_the_manifests_vars_and_forwarded_variables_as_up_does() {
    let text = "[sandbox]\nname = \"fleet-project\"\n\n\
                [env]\nprovider = \"nix\"\nforward = [\"HOME\"]\n\n\
                [env.vars]\nPATH = \"/usr/override/bin\"\nGREETING = \"hi\"\n";
    let manifest = devcroft::config::parse(text).unwrap().0;
    let launch = prepare(
        &HostUsr::new(),
        &manifest,
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap();
    let env = &launch.provider_env;
    assert_eq!(env.get("GREETING").map(String::as_str), Some("hi"));
    // Over the provider's value, which is what makes the key useful; the
    // shell's and the runtime's directories follow it.
    assert!(env["PATH"].starts_with("/usr/override/bin:"), "{env:?}");
    assert_eq!(env.get("HOME"), std::env::var("HOME").ok().as_ref());

    // What fleet does not carry is refused by name, never dropped.
    let text = "[sandbox]\nname = \"fleet-project\"\n\n[env]\nprovider = \"nix\"\n\n\
                [ssh]\nforward_agent = true\n";
    let err = prepare(
        &HostUsr::new(),
        &devcroft::config::parse(text).unwrap().0,
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap_err();
    assert!(matches!(err, PrepareError::Config(_)), "{err}");
    assert!(err.to_string().contains("ssh.forward_agent"), "{err}");
}

/// `workspace-isolation`: an agent never receives the Nix daemon socket or a
/// writable store, and a manifest asking for either is refused by name. The
/// view mounts exactly the plan's grants, so these would otherwise put the
/// socket (or a writable store) in every agent.
#[test]
fn a_grant_reaching_the_daemon_or_writing_the_store_is_refused() {
    let socket = Path::new(devcroft::provider::NIX_DAEMON_SOCKET);
    if !socket.exists() {
        eprintln!("skipping: no Nix daemon socket on this host, so no grant can reach one");
        return;
    }
    struct WithGrant(&'static str);
    impl ProviderEntry for WithGrant {
        fn resolve(&self, _: &Path) -> Result<Resolution, ProviderError> {
            Ok(Resolution {
                env: [("PATH".to_owned(), "/usr/bin".to_owned())].into(),
                unset: Vec::new(),
                read_only_grants: vec![self.0.to_owned()],
                activation_script: None,
                services: ServiceSupport::Unsupported,
                ran_activation_hook: false,
            })
        }
        fn fingerprint(&self, _: &Path) -> Result<String, ProviderError> {
            Ok(String::new())
        }
        fn tier(&self) -> Tier {
            Tier::Closure
        }
        fn static_name(&self) -> &'static str {
            "nix"
        }
    }
    let try_prepare = |grant: &'static str, ws: &Path| {
        prepare(
            &WithGrant(grant),
            &manifest(""),
            ws,
            "a1",
            exe(),
            "key",
            Limits::default(),
            true,
        )
    };
    for (grant, names) in [
        ("/nix/var/nix/daemon-socket", "daemon socket"),
        ("/nix", "daemon socket"),
    ] {
        let err = try_prepare(grant, &workspace("w")).unwrap_err();
        assert!(matches!(err, PrepareError::Config(_)), "{grant}: {err}");
        assert!(err.to_string().contains(names), "{grant}: {err}");
    }
    // Reading the store is what every agent does with its toolchain.
    try_prepare("/nix/store", &workspace("w")).unwrap();
    // Putting the project workspace itself inside `/nix/store` makes the
    // store writable (`workspace`), which must also be refused when the path exists.
    if Path::new("/nix/store").is_dir() {
        let err = prepare(
            &HostUsr::new(),
            &manifest(""),
            Path::new("/nix/store"),
            "a1",
            exe(),
            "key",
            Limits::default(),
            true,
        )
        .unwrap_err();
        assert!(matches!(err, PrepareError::Config(_)), "{err}");
        assert!(err.to_string().contains("store writable"), "{err}");
    }
}

/// What an agent needs to run inside that a project never declares
/// (`add-agent-workload` 6.3): its own `/proc`, which a Bun-built agent
/// aborts without, and the CA bundle its environment names, which the view
/// would otherwise lack.
#[test]
fn an_agent_reads_its_own_proc_and_the_ca_bundle_its_environment_names() {
    struct WithBundle(HostUsr, String);
    impl ProviderEntry for WithBundle {
        fn resolve(&self, root: &Path) -> Result<Resolution, ProviderError> {
            let mut r = self.0.resolve(root)?;
            r.env.insert("SSL_CERT_FILE".to_owned(), self.1.clone());
            Ok(r)
        }
        fn fingerprint(&self, root: &Path) -> Result<String, ProviderError> {
            self.0.fingerprint(root)
        }
        fn tier(&self) -> Tier {
            Tier::Closure
        }
        fn static_name(&self) -> &'static str {
            "nix"
        }
    }
    // The measured host's spelling: a link in `/usr/lib`, which the provider
    // grants, to a bundle outside every grant.
    let spelled = "/usr/lib/ssl/cert.pem";
    let Ok(bundle) = std::fs::canonicalize(spelled) else {
        eprintln!("skipping: no {spelled} on this host");
        return;
    };
    let bundle = bundle.to_string_lossy().into_owned();
    if bundle.starts_with("/usr/") {
        eprintln!("skipping: {spelled} resolves inside /usr, which is already granted");
        return;
    }
    let launch = prepare(
        &WithBundle(HostUsr::new(), spelled.to_owned()),
        &manifest(""),
        &workspace("w"),
        "a1",
        exe(),
        "key",
        Limits::default(),
        true,
    )
    .unwrap();
    let policy = launch.policy.as_ref().expect("a compiled policy");
    let origin_of = |path: &str| {
        policy
            .filesystem_read
            .iter()
            .find(|g| g.value == path)
            .map(|g| g.origin.to_string())
    };
    assert_eq!(origin_of("/proc").as_deref(), Some("pid-namespace"));
    assert!(launch.plan.filesystem_read.iter().any(|g| g == "/proc"));
    assert_eq!(origin_of(&bundle).as_deref(), Some("trust-store"));
    // Pointed at where the grant is mounted, not through the link.
    assert_eq!(launch.provider_env.get("SSL_CERT_FILE"), Some(&bundle));
}
