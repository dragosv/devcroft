//! Integration tests for `add-agent-packages` tasks 2.4, 2.4b, and 2.5:
//! selection state machine, deterministic auth mode precedence, `--agent-upgrade`,
//! policy-only staleness, `mode1_recipes` retention, copyable remedies,
//! symlink-safe `O_NOFOLLOW` auth state drop, credential commands, `doctor`, and `status`.

use std::collections::BTreeMap;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use devcroft::agent_package::abi::HostPlatform;
use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::credential_cmd::{
    CredentialCmdOptions, CredentialStatus, inspect_credential_status, resolve_api_key_for_up,
};
use devcroft::agent_package::enforce_or_drop_auth_state;
use devcroft::agent_package::recipe::{RecipeSource, parse_recipe};
use devcroft::agent_package::selection::{
    AgentCliFlags, RemedyTarget, SelectionContext, check_agent_staleness,
    format_retained_state_line, resolve_selection, retained_mode1_state_paths,
    update_mode1_recipes,
};
use devcroft::config::{AgentSelectionConfig, UserConfig};
use devcroft::lifecycle::{AgentMetaState, Meta, RecordedAgent};

fn scratch(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devcroft-agent-sel-it-{tag}-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn recipe_with_modes(
    name: &str,
    version: &str,
    host: &str,
    default_auth: &str,
    plat: &str,
) -> String {
    let libc_line = if plat.starts_with("linux-") {
        "libc = \"musl\"\n"
    } else {
        ""
    };
    format!(
        r#"schema_version = 1
name = "{name}"
version = "{version}"
acp = false
state_paths = [".config/{name}", ".local/{name}/state"]
hosts = ["{host}"]
default_auth = "{default_auth}"

[components]
{name} = "{version}"

[entrypoints]
interactive = ["bin/{name}"]

[launch.env]
APP_FLAG = "1"

[auth.api-key.broker]
host = "{host}"
header = "authorization"
env = "TEST_KEY"
endpoint_env = "TEST_ENDPOINT"

[auth.login.state.{plat}]
paths = [".auth/login.token"]
json_keys = [".claude.json#/oauthAccount", ".nested/cfg.json#/auth/token"]

[[platforms.{plat}.artifacts]]
url = "https://example.invalid/{name}-{version}.tar.gz"
sha256 = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
layout = "archive"
archive_format = "tar.gz"
arch = "aarch64"
min_os = "13.0"
{libc_line}
"#
    )
}

fn stub_meta(project_root: &Path, agent_state: AgentMetaState) -> Meta {
    Meta {
        mise_object_id: None,
        pixi_object_id: None,
        project_root: project_root.to_string_lossy().into_owned(),
        provider: None,
        network_isolated: None,
        declared_ports: Vec::new(),
        service_port_bindings: Vec::new(),
        env_fingerprint: "fp".into(),
        read_only_grants: Vec::new(),
        resolved_backend: "process".into(),
        declared_services: Vec::new(),
        ran_activation_hook: false,
        activation_provisioned: false,
        post_create_pending: false,
        identity: None,
        sandbox_identity: None,
        shell: None,
        trust_store: Vec::new(),
        own_procfs: false,
        proxy_port: None,
        proxy_token: None,
        allocations: Vec::new(),
        service_ports: Vec::new(),
        policy_digest: None,
        tools: None,
        credentials: Vec::new(),
        brokers: Vec::new(),
        base_runtime: None,
        host_shell_grants: Vec::new(),
        session_locale: None,
        runtime_generation: None,
        runtime_object_id: None,
        agent_object_id: None,
        agent_state,
        mode1_recipes: BTreeMap::new(),
        keeper_protocol_version: devcroft::lifecycle::KEEPER_PROTOCOL_VERSION,
        agent_stripped_runtime_env: Vec::new(),
        agent_shell: None,
        runtime_host_libraries: Vec::new(),
        local_temp: None,
        macos_sdk_grant: None,
        brew_prefix: None,
        brew_hosts: Vec::new(),
        trust_state: None,
        manifest_sha256: None,
        approval_timestamp: None,
        not_applied: Vec::new(),
        manifest_visibility: None,
    }
}

fn sel_config(name: &str, version: Option<&str>, auth: Option<&str>) -> AgentSelectionConfig {
    AgentSelectionConfig {
        name: name.into(),
        version: version.map(str::to_string),
        auth: auth.map(str::to_string),
        strip_runtime_env: Vec::new(),
    }
}

#[test]
fn selection_state_machine_precedence_upgrade_staleness_and_mode1_retention() {
    let dir = scratch("selection");
    let repo = dir.join("repo");
    let sub = repo.join("sub");
    let outside = dir.join("outside");
    let sb_home = repo.join(".devcroft/wt2/home");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&sb_home).unwrap();
    std::fs::write(
        repo.join("devcroft.toml"),
        "[sandbox]\nname = \"default\"\n",
    )
    .unwrap();

    let host = HostPlatform::current().unwrap();
    let plat = host.platform_id.as_str();

    let cat_v1 = Catalog {
        recipes: vec![
            parse_recipe(
                &recipe_with_modes("alpha", "1.0.0", "api.alpha.test", "api-key", plat),
                RecipeSource::Embedded,
            )
            .unwrap(),
            parse_recipe(
                &recipe_with_modes("beta", "2.0.0", "api.beta.test", "login", plat),
                RecipeSource::Embedded,
            )
            .unwrap(),
        ],
    };

    // 1. Brand-new Unset -> plain up without [agent] records Unset.
    let outcome = resolve_selection(&SelectionContext {
        existing_meta: None,
        recreate: false,
        flags: &AgentCliFlags::default(),
        user_agent: None,
        catalog: &cat_v1,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    assert_eq!(outcome.next_state, AgentMetaState::Unset);

    // 2. Unset sandbox + later configured `[agent]`:
    //    - plain up keeps Unset;
    //    - `--agent alpha` without `--recreate` fails with `cd <repo> && devcroft up --name wt2 --agent alpha --recreate` when run outside repo;
    //    - `up --recreate` (no flags) adopts `[agent]`.
    let unset_meta = stub_meta(&repo, AgentMetaState::Unset);
    let ua_alpha = sel_config("alpha", Some("1.0.0"), Some("login"));

    let plain_on_unset = resolve_selection(&SelectionContext {
        existing_meta: Some(&unset_meta),
        recreate: false,
        flags: &AgentCliFlags::default(),
        user_agent: Some(&ua_alpha),
        catalog: &cat_v1,
        platform: plat,
        cwd: &outside,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    assert_eq!(plain_on_unset.next_state, AgentMetaState::Unset);

    let add_without_recreate = resolve_selection(&SelectionContext {
        existing_meta: Some(&unset_meta),
        recreate: false,
        flags: &AgentCliFlags {
            agent: Some("alpha".into()),
            ..Default::default()
        },
        user_agent: Some(&ua_alpha),
        catalog: &cat_v1,
        platform: plat,
        cwd: &outside,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap_err();
    assert_eq!(add_without_recreate.layer(), "config");
    let canon_repo = repo.canonicalize().unwrap();
    let expected_remedy = format!(
        "cd {} && devcroft up --name wt2 --agent alpha --recreate",
        canon_repo.display()
    );
    assert!(
        add_without_recreate.to_string().contains(&expected_remedy),
        "got `{}` expected `{expected_remedy}`",
        add_without_recreate
    );

    let adopt_on_recreate = resolve_selection(&SelectionContext {
        existing_meta: Some(&unset_meta),
        recreate: true,
        flags: &AgentCliFlags::default(),
        user_agent: Some(&ua_alpha),
        catalog: &cat_v1,
        platform: plat,
        cwd: &sub,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    let AgentMetaState::Selected(rec_alpha) = adopt_on_recreate.next_state.clone() else {
        panic!("expected Selected");
    };
    assert_eq!(rec_alpha.recipe, "alpha");
    assert_eq!(rec_alpha.auth_mode, "login");
    assert_eq!(rec_alpha.selection_provenance, "config");

    // 3. Opt-out (`Disabled`) persists across plain up and `up --recreate`, even with [agent] set.
    let disabled_meta = stub_meta(&repo, AgentMetaState::Disabled);
    for recreate in [false, true] {
        let kept = resolve_selection(&SelectionContext {
            existing_meta: Some(&disabled_meta),
            recreate,
            flags: &AgentCliFlags::default(),
            user_agent: Some(&ua_alpha),
            catalog: &cat_v1,
            platform: plat,
            cwd: &repo,
            project_root: &repo,
            sandbox_name: "default",
            manifest_sandbox_name: "default",
        })
        .unwrap();
        assert_eq!(kept.next_state, AgentMetaState::Disabled);
    }

    // 4. Switching recipes (`alpha` v1.0.0 login -> `beta` without flags carrying over):
    //    Wait: `[agent]` names `alpha`, so `beta` gets `beta`'s own `default_auth` (`login`)
    //    and drops `alpha`'s `version`. If `ua_alpha` had `"api-key"` while beta has default `"login"`,
    //    `beta` stays `"login"` and ignores `alpha`'s `"1.0.0"`.
    let alpha_api_meta = stub_meta(
        &repo,
        AgentMetaState::Selected(Box::new(RecordedAgent {
            auth_mode: "api-key".into(),
            ..(*rec_alpha).clone()
        })),
    );
    let ua_alpha_apikey = sel_config("alpha", Some("1.0.0"), Some("api-key"));
    let switched = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: true,
        flags: &AgentCliFlags {
            agent: Some("beta".into()),
            ..Default::default()
        },
        user_agent: Some(&ua_alpha_apikey),
        catalog: &cat_v1,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    let AgentMetaState::Selected(rec_beta) = switched.next_state.clone() else {
        panic!("expected beta Selected");
    };
    assert_eq!(rec_beta.recipe, "beta");
    assert_eq!(rec_beta.resolved_version, "2.0.0");
    assert_eq!(rec_beta.auth_mode, "login");
    assert_eq!(rec_beta.requested_version, None);

    // 5. Auth mode 4-tier precedence:
    //    Recorded `alpha` with `api-key` + global `[agent] name = "alpha", auth = "login"`:
    //    - Recreate with `--agent alpha` (no `--agent-auth`, no `--agent-from-config`): keeps Meta's `api-key`!
    //    - Recreate with `--agent-from-config`: uses `[agent] auth` (`login`)!
    //    - Recreate with `--agent alpha --agent-auth login`: `--agent-auth` wins!
    let keep_meta_mode = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: true,
        flags: &AgentCliFlags {
            agent: Some("alpha".into()),
            ..Default::default()
        },
        user_agent: Some(&ua_alpha),
        catalog: &cat_v1,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    assert!(matches!(
        keep_meta_mode.next_state,
        AgentMetaState::Selected(ref r) if r.auth_mode == "api-key"
    ));

    let from_cfg_mode = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: true,
        flags: &AgentCliFlags {
            agent_from_config: true,
            ..Default::default()
        },
        user_agent: Some(&ua_alpha),
        catalog: &cat_v1,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    assert!(matches!(
        from_cfg_mode.next_state,
        AgentMetaState::Selected(ref r) if r.auth_mode == "login"
    ));
    assert!(from_cfg_mode.auth_transition.is_some());

    // `--agent-from-config` with absent `[agent]` refuses naming `--no-agent`.
    let no_cfg_err = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: true,
        flags: &AgentCliFlags {
            agent_from_config: true,
            ..Default::default()
        },
        user_agent: None,
        catalog: &cat_v1,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap_err();
    assert_eq!(no_cfg_err.layer(), "config");
    assert!(
        no_cfg_err.to_string().contains("--no-agent"),
        "{no_cfg_err}"
    );

    // 6. Upgrade devcroft recipe (`hosts` changed, same binary `object_id`):
    //    - `up --recreate` without `--agent-upgrade` keeps exact recorded snapshot;
    //    - `check_agent_staleness` detects stale recipe & prints `cd <repo> && devcroft up --name wt2 --recreate --agent-upgrade` from outside;
    //    - `up --recreate --agent-upgrade` computes `UpgradeDiff` printing changed hosts & unchanged object.
    let cat_v2_policy_only = Catalog {
        recipes: vec![
            parse_recipe(
                &recipe_with_modes("alpha", "1.0.0", "api2.alpha.test", "api-key", plat)
                    .replace("APP_FLAG = \"1\"", "APP_FLAG = \"2\""),
                RecipeSource::Embedded,
            )
            .unwrap(),
        ],
    };
    let recreate_no_upgrade = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: true,
        flags: &AgentCliFlags::default(),
        user_agent: Some(&ua_alpha),
        catalog: &cat_v2_policy_only,
        platform: plat,
        cwd: &outside,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    assert_eq!(recreate_no_upgrade.next_state, alpha_api_meta.agent_state);

    let AgentMetaState::Selected(ref rec_snap) = alpha_api_meta.agent_state else {
        unreachable!()
    };
    let staleness = check_agent_staleness(
        rec_snap,
        &cat_v2_policy_only,
        None,
        &RemedyTarget {
            cwd: &outside,
            project_root: &repo,
            sandbox_name: "wt2",
            manifest_sandbox_name: "default",
        },
    );
    assert!(staleness.stale);
    assert_eq!(
        staleness.upgrade_command,
        format!(
            "cd {} && devcroft up --name wt2 --recreate --agent-upgrade",
            canon_repo.display()
        )
    );

    let upgraded = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: true,
        flags: &AgentCliFlags {
            agent_upgrade: true,
            ..Default::default()
        },
        user_agent: Some(&ua_alpha),
        catalog: &cat_v2_policy_only,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    let diff = upgraded.upgrade_diff.expect("upgrade_diff expected");
    assert_eq!(diff.old_object_id, diff.new_object_id);
    assert_eq!(diff.added_hosts, vec!["api2.alpha.test"]);
    assert_eq!(diff.removed_hosts, vec!["api.alpha.test"]);
    let summary = diff.format_summary();
    assert!(
        summary.contains("api2.alpha.test") && summary.contains("api.alpha.test"),
        "{summary}"
    );

    // 7. Recorded recipe removed from newer release -> plain `up` still starts cleanly with snapshot!
    let empty_cat = Catalog { recipes: vec![] };
    let still_starts = resolve_selection(&SelectionContext {
        existing_meta: Some(&alpha_api_meta),
        recreate: false,
        flags: &AgentCliFlags::default(),
        user_agent: None,
        catalog: &empty_cat,
        platform: plat,
        cwd: &repo,
        project_root: &repo,
        sandbox_name: "wt2",
        manifest_sandbox_name: "default",
    })
    .unwrap();
    assert_eq!(still_starts.next_state, alpha_api_meta.agent_state);

    // 8. `mode1_recipes` retention across switches and `--no-agent`, plus retained state disclosure.
    let m1 = update_mode1_recipes(&BTreeMap::new(), &alpha_api_meta.agent_state);
    let m2 = update_mode1_recipes(&m1, &switched.next_state);
    let m3 = update_mode1_recipes(&m2, &AgentMetaState::Disabled);
    assert!(m3.contains_key("alpha") && m3.contains_key("beta"));

    std::fs::create_dir_all(sb_home.join(".config/alpha")).unwrap();
    let retained = retained_mode1_state_paths(&m3, None, &sb_home);
    assert_eq!(
        retained,
        vec![("alpha".to_string(), ".config/alpha".to_string())]
    );
    let line = format_retained_state_line(&retained).unwrap();
    assert!(
        line.contains(".config/alpha") && line.contains("project processes can still read it"),
        "{line}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn auth_state_transition_refusal_safe_drop_and_symlink_protection() {
    let dir = scratch("auth-drop");
    let sb_home = dir.join("proj/.devcroft/default/home");
    let host_secret = dir.join("precious-host-file");
    std::fs::create_dir_all(sb_home.join(".auth")).unwrap();
    std::fs::create_dir_all(sb_home.join(".nested")).unwrap();
    std::fs::write(&host_secret, "DO_NOT_TOUCH").unwrap();

    let host = HostPlatform::current().unwrap();
    let loaded = parse_recipe(
        &recipe_with_modes(
            "claude-like",
            "1.0.0",
            "api.example.com",
            "login",
            &host.platform_id,
        ),
        RecipeSource::Embedded,
    )
    .unwrap();
    let login_state = loaded
        .auth
        .get("login")
        .unwrap()
        .state
        .get(&host.platform_id);

    std::fs::write(sb_home.join(".auth/login.token"), "tok").unwrap();
    std::fs::write(sb_home.join(".auth/keep.txt"), "keep").unwrap();
    std::fs::write(
        sb_home.join(".claude.json"),
        r#"{"oauthAccount":{"email":"a@b.c"},"theme":"dark","custom":[1,2]}"#,
    )
    .unwrap();
    std::fs::write(
        sb_home.join(".nested/cfg.json"),
        r#"{"auth":{"token":"secret","region":"us"},"other":true}"#,
    )
    .unwrap();

    // 1. Transition without `--drop-auth-state` fails at config naming paths & json_keys.
    let err = enforce_or_drop_auth_state(
        &sb_home,
        "claude-like",
        "login",
        "api-key",
        login_state,
        false,
    )
    .unwrap_err();
    assert_eq!(err.layer(), "config");
    let msg = err.to_string();
    assert!(msg.contains(".auth/login.token"), "{msg}");
    assert!(msg.contains(".claude.json#/oauthAccount"), "{msg}");
    assert!(sb_home.join(".auth/login.token").exists());

    // 2. `--drop-auth-state` removes ONLY declared paths and json_keys, keeping unrelated settings.
    enforce_or_drop_auth_state(
        &sb_home,
        "claude-like",
        "login",
        "api-key",
        login_state,
        true,
    )
    .unwrap();
    assert!(!sb_home.join(".auth/login.token").exists());
    assert_eq!(
        std::fs::read_to_string(sb_home.join(".auth/keep.txt")).unwrap(),
        "keep"
    );

    let claude_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sb_home.join(".claude.json")).unwrap())
            .unwrap();
    assert!(claude_json.get("oauthAccount").is_none());
    assert_eq!(
        claude_json.get("theme").and_then(|v| v.as_str()),
        Some("dark")
    );
    assert_eq!(claude_json.get("custom"), Some(&serde_json::json!([1, 2])));

    let cfg_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sb_home.join(".nested/cfg.json")).unwrap())
            .unwrap();
    assert!(cfg_json["auth"].get("token").is_none());
    assert_eq!(cfg_json["auth"]["region"], "us");
    assert_eq!(cfg_json["other"], true);

    // 3. Symlink planted at `.claude.json` is refused at layer `config` and host target survives untouched.
    std::fs::remove_file(sb_home.join(".claude.json")).unwrap();
    symlink(&host_secret, sb_home.join(".claude.json")).unwrap();
    let err = enforce_or_drop_auth_state(
        &sb_home,
        "claude-like",
        "login",
        "api-key",
        login_state,
        true,
    )
    .unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");
    assert_eq!(
        std::fs::read_to_string(&host_secret).unwrap(),
        "DO_NOT_TOUCH"
    );

    // 4. Malformed JSON at `.claude.json` is refused at config without overwriting it.
    std::fs::remove_file(sb_home.join(".claude.json")).unwrap();
    std::fs::write(sb_home.join(".claude.json"), "{not valid json").unwrap();
    let err = enforce_or_drop_auth_state(
        &sb_home,
        "claude-like",
        "login",
        "api-key",
        login_state,
        true,
    )
    .unwrap_err();
    assert_eq!(err.layer(), "config", "{err}");
    assert_eq!(
        std::fs::read_to_string(sb_home.join(".claude.json")).unwrap(),
        "{not valid json"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn credential_command_execution_limits_and_cli_doctor_status() {
    let dir = scratch("cred-cmd");
    let user_home = dir.join("user-home");
    let checkout = dir.join("checkout");
    let marker = dir.join("cmd-ran-marker");
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&checkout).unwrap();

    // Script that checks pwd == canon(user_home), checks stdin is closed (EOF), writes marker, prints secret + CRLF.
    let helper = dir.join("cred-helper.sh");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\npwd > {}\nif read -r _line; then exit 44; fi\ntouch {}\nprintf 'sk-real-secret-value\\r\\n'\n",
            dir.join("pwd.txt").display(),
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut creds = BTreeMap::new();
    creds.insert(
        "goose".to_string(),
        vec![helper.to_string_lossy().into_owned()],
    );

    let fail_script = dir.join("fail.sh");
    std::fs::write(&fail_script, "#!/bin/sh\necho sk-leaked-on-err\nexit 7\n").unwrap();
    std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    creds.insert(
        "fail-rec".to_string(),
        vec![fail_script.to_string_lossy().into_owned()],
    );

    let empty_script = dir.join("empty.sh");
    std::fs::write(&empty_script, "#!/bin/sh\nprintf '   \\n\\n'\n").unwrap();
    std::fs::set_permissions(&empty_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    creds.insert(
        "empty-rec".to_string(),
        vec![empty_script.to_string_lossy().into_owned()],
    );

    let slow_script = dir.join("slow.sh");
    std::fs::write(&slow_script, "#!/bin/sh\nsleep 2\necho late\n").unwrap();
    std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    creds.insert(
        "slow-rec".to_string(),
        vec![slow_script.to_string_lossy().into_owned()],
    );

    let cfg = UserConfig {
        agent_credentials: creds,
        ..Default::default()
    };
    let opts = CredentialCmdOptions {
        user_home: user_home.clone(),
        timeout: Duration::from_millis(500),
        stdin_is_tty: false,
    };

    // 1. Non-empty host var skips credential command completely.
    let val = resolve_api_key_for_up(
        "goose",
        "OPENAI_API_KEY",
        Some("sk-host-env".into()),
        &cfg,
        &opts,
    )
    .unwrap();
    assert_eq!(val.as_str(), "sk-host-env");
    assert!(!marker.exists());

    // 2. Empty `""` or unset runs command once in user_home with stdin closed and trims `\r\n`.
    let val = resolve_api_key_for_up("goose", "OPENAI_API_KEY", Some(String::new()), &cfg, &opts)
        .unwrap();
    assert_eq!(val.as_str(), "sk-real-secret-value");
    assert!(marker.exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("pwd.txt")).unwrap().trim(),
        user_home.canonicalize().unwrap().to_string_lossy()
    );

    // 3. Non-zero exit / empty / timeout fail at layer `config` and never leak stdout secret.
    let err_fail =
        resolve_api_key_for_up("fail-rec", "OPENAI_API_KEY", None, &cfg, &opts).unwrap_err();
    assert_eq!(err_fail.layer(), "config");
    assert!(
        !err_fail.to_string().contains("sk-leaked-on-err"),
        "{err_fail}"
    );

    let err_empty =
        resolve_api_key_for_up("empty-rec", "OPENAI_API_KEY", None, &cfg, &opts).unwrap_err();
    assert_eq!(err_empty.layer(), "config");
    assert!(err_empty.to_string().contains("empty"), "{err_empty}");

    let err_slow =
        resolve_api_key_for_up("slow-rec", "OPENAI_API_KEY", None, &cfg, &opts).unwrap_err();
    assert_eq!(err_slow.layer(), "config");
    assert!(err_slow.to_string().contains("timed out"), "{err_slow}");

    // 4. `inspect_credential_status` read-only labels match spec exact strings.
    assert_eq!(
        inspect_credential_status("OPENAI_API_KEY", &cfg, "goose", Some("x")).to_string(),
        "present in host environment"
    );
    assert_eq!(
        inspect_credential_status("OPENAI_API_KEY", &cfg, "goose", None).to_string(),
        "configured (not run)"
    );
    assert_eq!(
        inspect_credential_status("OPENAI_API_KEY", &cfg, "missing-rec", Some("")).to_string(),
        "missing"
    );
    let _ = CredentialStatus::Missing;

    // 5. CLI `doctor` never executes the credential command and prints accurate status.
    let _ = std::fs::remove_file(&marker);
    let xdg = dir.join("xdg");
    let cfg_dir = xdg.join("devcroft");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "[agent]\nname = \"goose\"\n\n[agent.credentials.goose]\ncommand = [\"{}\"]\n",
            helper.display()
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_devcroft");
    let doc_cfg = Command::new(bin)
        .arg("doctor")
        .env("HOME", &user_home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove("OPENAI_API_KEY")
        .current_dir(&checkout)
        .output()
        .unwrap();
    assert!(
        doc_cfg.status.success(),
        "{}",
        String::from_utf8_lossy(&doc_cfg.stderr)
    );
    let out = String::from_utf8_lossy(&doc_cfg.stdout);
    assert!(
        out.contains("agent credential (goose / OPENAI_API_KEY): configured (not run)"),
        "{out}"
    );
    assert!(
        !marker.exists(),
        "doctor MUST NOT execute credential command"
    );

    let doc_env = Command::new(bin)
        .arg("doctor")
        .env("HOME", &user_home)
        .env("XDG_CONFIG_HOME", &xdg)
        .env("OPENAI_API_KEY", "sk-live")
        .current_dir(&checkout)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&doc_env.stdout).contains("present in host environment"));

    // 6. CLI `status wt2` & `status --sandbox wt2` outside project root print stale agent + `cd <repo> && devcroft up --name wt2 --recreate --agent-upgrade`.
    let repo = dir.join("named-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("devcroft.toml"),
        "[sandbox]\nname = \"default\"\n",
    )
    .unwrap();
    let host = HostPlatform::current().unwrap();
    let stale_loaded = parse_recipe(
        &recipe_with_modes(
            "goose",
            "1.62.0",
            "old.openai.example",
            "api-key",
            &host.platform_id,
        ),
        RecipeSource::Embedded,
    )
    .unwrap();
    let stale_res = stale_loaded.resolve(&host.platform_id, None).unwrap();
    let state_dir = user_home.join(".local/share/devcroft/wt2");
    std::fs::create_dir_all(&state_dir).unwrap();
    let meta = stub_meta(
        &repo,
        AgentMetaState::Selected(Box::new(RecordedAgent {
            recipe: "goose".into(),
            requested_version: None,
            resolved_version: "1.62.0".into(),
            auth_mode: "api-key".into(),
            source: "embedded".into(),
            selection_provenance: "config".into(),
            protocol_version: 1,
            object_id: stale_res.object_id(),
            recipe_digest: stale_res.recipe_digest(),
            resolved_recipe: stale_res,
        })),
    );
    std::fs::write(
        state_dir.join("meta.json"),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();

    for status_args in [vec!["status", "wt2"], vec!["status", "--sandbox", "wt2"]] {
        let st = Command::new(bin)
            .args(&status_args)
            .env("HOME", &user_home)
            .env("XDG_CONFIG_HOME", &xdg)
            .current_dir(&checkout)
            .output()
            .unwrap();
        assert!(
            st.status.success(),
            "{status_args:?}: {}",
            String::from_utf8_lossy(&st.stderr)
        );
        let txt = String::from_utf8_lossy(&st.stdout);
        let canon_repo = repo.canonicalize().unwrap();
        let expected_cmd = format!(
            "cd {} && devcroft up --name wt2 --recreate --agent-upgrade",
            canon_repo.display()
        );
        assert!(txt.contains("agent: goose 1.62.0"), "{txt}");
        assert!(txt.contains("tier=artifact"), "{txt}");
        assert!(txt.contains("stale"), "{txt}");
        assert!(
            txt.contains(&expected_cmd),
            "expected `{expected_cmd}` in:\n{txt}"
        );
    }

    // 7. `cli_up` flag validation rejects bad flags with exit 2 at layer config.
    let bad_upgrade = Command::new(bin)
        .args(["up", "--agent-upgrade"])
        .env("HOME", &user_home)
        .env("XDG_CONFIG_HOME", &xdg)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(bad_upgrade.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_upgrade.stderr).contains("--recreate"));

    let bad_from_cfg = Command::new(bin)
        .args(["up", "--recreate", "--yes", "--agent-from-config"])
        .env("HOME", &user_home)
        .env("XDG_CONFIG_HOME", dir.join("empty-xdg"))
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(bad_from_cfg.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_from_cfg.stderr).contains("--no-agent"));

    let _ = std::fs::remove_dir_all(dir);
}
