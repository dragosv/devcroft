//! `devcroft agent acp` planning (`add-agent-editor-acp` tasks 1.1 and 1.2):
//! every refusal is immediate, names the exact command, and starts nothing;
//! a sandbox attaches only when its liveness is `Running`.

use std::path::{Path, PathBuf};

use devcroft::agent_package::catalog::Catalog;
use devcroft::agent_package::recipe::{RecipeSource, ResolvedRecipe, parse_recipe};
use devcroft::agent_package::{
    TargetResolveRequest, plan_agent_acp, resolve_acp_argv, resolve_target, zed_config,
};
use devcroft::config::UserConfig;
use devcroft::lifecycle::{AgentMetaState, Liveness, Meta, RecordedAgent};

fn scratch(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "/tmp/dcacp-{tag}-{}-{:x}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A recipe named `name`; `acp` adds an ACP entrypoint, `endpoint_args`
/// a broker that takes its endpoint as an argument.
fn recipe(name: &str, acp: bool, endpoint_args: bool) -> ResolvedRecipe {
    let (acp_top, acp_entry) = if acp {
        ("acp = true\n", format!("acp = [\"bin/{name}\", \"acp\"]\n"))
    } else {
        ("", String::new())
    };
    let auth = if endpoint_args {
        r#"[auth.api-key.broker]
host = "api.example.com"
header = "authorization"
env = "EXAMPLE_API_KEY"
endpoint_env = "EXAMPLE_BASE_URL"
endpoint_args = ["--endpoint", "{endpoint}"]
"#
        .to_string()
    } else {
        "[auth.no-auth]\nplatforms = [\"macos-arm64\"]\n".to_string()
    };
    let mode = if endpoint_args { "api-key" } else { "no-auth" };
    let toml = format!(
        r#"schema_version = 1
name = "{name}"
version = "1.0.0"
{acp_top}default_auth = "{mode}"
state_paths = [".{name}"]
hosts = []

[components]
c = "1.0.0"

[entrypoints]
interactive = ["bin/{name}"]
{acp_entry}
{auth}
[[platforms.macos-arm64.artifacts]]
layout = "single-binary"
dest = "bin/{name}"
url = "https://example.invalid/{name}"
sha256 = "sha256:{sha}"
arch = "aarch64"
min_os = "13.0"
"#,
        sha = "0".repeat(64)
    );
    let loaded = parse_recipe(&toml, RecipeSource::Embedded).unwrap();
    loaded.resolve("macos-arm64", Some(mode)).unwrap()
}

fn recorded(resolved: ResolvedRecipe) -> RecordedAgent {
    RecordedAgent {
        recipe: resolved.name.clone(),
        requested_version: None,
        resolved_version: "1.0.0".into(),
        auth_mode: "no-auth".into(),
        source: "embedded".into(),
        selection_provenance: "[agent]".into(),
        protocol_version: 1,
        object_id: resolved.object_id(),
        recipe_digest: resolved.recipe_digest(),
        resolved_recipe: resolved,
    }
}

fn meta(project_root: &Path, agent_state: AgentMetaState) -> Meta {
    let mut value = serde_json::json!({
        "project_root": project_root.to_string_lossy(),
        "env_fingerprint": "fp",
        "resolved_backend": "seatbelt",
        "keeper_protocol_version": devcroft::lifecycle::KEEPER_PROTOCOL_VERSION,
    });
    value["agent_state"] = serde_json::to_value(&agent_state).unwrap();
    serde_json::from_value(value).expect("a minimal Meta deserializes")
}

/// A project at `<root>/proj` named `proj`, with `meta` recorded under
/// `<root>/state` when given.
fn project(root: &Path, recorded_meta: Option<AgentMetaState>) -> (PathBuf, PathBuf) {
    let proj = root.join("proj");
    let state = root.join("state");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(proj.join("devcroft.toml"), "[sandbox]\nname = \"proj\"\n").unwrap();
    if let Some(agent_state) = recorded_meta {
        let dir = state.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            serde_json::to_vec_pretty(&meta(&proj, agent_state)).unwrap(),
        )
        .unwrap();
    }
    (proj, state)
}

fn plan(
    root: &Path,
    agent_state: Option<AgentMetaState>,
    cli_recipe: Option<&str>,
    liveness: Liveness,
) -> Result<devcroft::agent_package::AcpAttach, String> {
    let (proj, state) = project(root, agent_state);
    let target = resolve_target(&TargetResolveRequest {
        sandbox: None,
        cwd: &proj,
        state_root: Some(&state),
    })
    .unwrap();
    let catalog = Catalog::load().unwrap();
    plan_agent_acp(
        &target,
        cli_recipe,
        &proj,
        &UserConfig::default(),
        &catalog,
        liveness,
    )
    .map_err(|e| {
        assert_eq!(e.layer(), "config", "{e}");
        assert_eq!(e.exit_code(), 2);
        e.to_string()
    })
}

#[test]
fn refusals_name_the_exact_command_and_start_nothing() {
    let root = scratch("refuse");
    let acp_agent = || AgentMetaState::Selected(Box::new(recorded(recipe("acpfix", true, false))));

    // No Meta and nothing selected.
    let e = plan(&root.join("a"), None, None, Liveness::Down).unwrap_err();
    assert!(e.contains("no agent recipe selected"), "{e}");

    // No Meta; the catalog's claude-code declares no ACP endpoint.
    let e = plan(&root.join("b"), None, Some("claude-code"), Liveness::Down).unwrap_err();
    assert!(e.contains("has no ACP endpoint"), "{e}");
    assert!(e.contains("devcroft agent run claude-code"), "{e}");

    // No Meta; goose has one, and the sandbox was never brought up.
    let e = plan(&root.join("c"), None, Some("goose"), Liveness::Down).unwrap_err();
    assert!(e.contains("is not up"), "{e}");
    assert!(e.contains("devcroft up --agent goose"), "{e}");

    // A sandbox that never had a selection is not widened.
    let e = plan(
        &root.join("d"),
        Some(AgentMetaState::Unset),
        Some("goose"),
        Liveness::Running,
    )
    .unwrap_err();
    assert!(e.contains("devcroft up --recreate --agent goose"), "{e}");
    let e = plan(
        &root.join("e"),
        Some(AgentMetaState::Disabled),
        None,
        Liveness::Running,
    )
    .unwrap_err();
    assert!(
        e.contains("--no-agent") && e.contains("devcroft up --recreate"),
        "{e}"
    );

    // Another recipe than the recorded one.
    let e = plan(
        &root.join("f"),
        Some(acp_agent()),
        Some("goose"),
        Liveness::Running,
    )
    .unwrap_err();
    assert!(e.contains("runs recorded agent `acpfix`"), "{e}");
    assert!(e.contains("devcroft up --recreate --agent goose"), "{e}");

    // Stopped, and being prepared.
    let e = plan(&root.join("g"), Some(acp_agent()), None, Liveness::Down).unwrap_err();
    assert!(
        e.contains("is not running") && e.contains("devcroft up"),
        "{e}"
    );
    assert!(!e.contains("--recreate"), "{e}");
    let e = plan(
        &root.join("h"),
        Some(acp_agent()),
        None,
        Liveness::Preparing,
    )
    .unwrap_err();
    assert!(e.contains("being prepared"), "{e}");
    assert!(e.contains("devcroft status proj"), "{e}");

    // A recorded recipe without an ACP entrypoint, and one whose broker
    // takes its endpoint as an argument.
    let no_acp = AgentMetaState::Selected(Box::new(recorded(recipe("cliony", false, false))));
    let e = plan(&root.join("i"), Some(no_acp), None, Liveness::Running).unwrap_err();
    assert!(e.contains("devcroft agent run cliony"), "{e}");
    let args = AgentMetaState::Selected(Box::new(recorded(recipe("argsep", true, true))));
    let e = plan(&root.join("j"), Some(args), None, Liveness::Running).unwrap_err();
    assert!(e.contains("endpoint as an argument"), "{e}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_running_sandbox_attaches_to_its_recorded_acp_entrypoint() {
    let root = scratch("attach");
    let rec = recorded(recipe("acpfix", true, false));
    let attach = plan(
        &root,
        Some(AgentMetaState::Selected(Box::new(rec.clone()))),
        Some("acpfix"),
        Liveness::Running,
    )
    .unwrap();
    assert_eq!(attach.recorded.recipe, "acpfix");
    // Not in the catalog any more: removed, not stale, so no note.
    assert_eq!(attach.stale_note, None);

    // The entrypoint resolves inside the object, exactly as declared.
    let content = root.join("object/content");
    std::fs::create_dir_all(content.join("bin")).unwrap();
    std::fs::write(content.join("bin/acpfix"), "").unwrap();
    let (cmd, args) = resolve_acp_argv(&content, &rec).unwrap();
    assert_eq!(cmd, content.join("bin/acpfix").to_string_lossy());
    assert_eq!(args, vec!["acp".to_string()]);

    // An `{object}/` argument becomes the object file's absolute path; one
    // that resolves outside the object is refused.
    let mut script = rec.clone();
    script.resolved_recipe.entrypoints.acp = Some(vec![
        "bin/acpfix".into(),
        "{object}/lib/index.js".into(),
        "--stdio".into(),
    ]);
    std::fs::create_dir_all(content.join("lib")).unwrap();
    std::fs::write(content.join("lib/index.js"), "").unwrap();
    let (_, args) = resolve_acp_argv(&content, &script).unwrap();
    assert_eq!(
        args,
        [
            content.join("lib/index.js").to_string_lossy().into_owned(),
            "--stdio".to_string()
        ]
    );
    std::fs::remove_file(content.join("lib/index.js")).unwrap();
    std::fs::write(root.join("outside.js"), "").unwrap();
    std::os::unix::fs::symlink(root.join("outside.js"), content.join("lib/index.js")).unwrap();
    let err = resolve_acp_argv(&content, &script).unwrap_err();
    assert!(err.to_string().contains("escapes object root"), "{err}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn zed_config_runs_this_binary_by_absolute_path_for_one_sandbox() {
    let out = zed_config(Path::new("/opt/devcroft/bin/devcroft"), "goose", "wt2");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let servers = v["agent_servers"].as_object().unwrap();
    assert_eq!(servers.len(), 1);
    let (id, entry) = servers.iter().next().unwrap();
    assert_eq!(id, "devcroft goose (wt2)");
    assert_eq!(entry["type"], "custom");
    assert_eq!(entry["command"], "/opt/devcroft/bin/devcroft");
    assert_eq!(
        entry["args"],
        serde_json::json!(["agent", "acp", "goose", "--sandbox", "wt2"])
    );
    assert_eq!(entry["env"], serde_json::json!({}));
}
