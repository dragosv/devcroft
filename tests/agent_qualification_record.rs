use std::collections::BTreeMap;

use devcroft::agent_qualification::{
    BackendKind, BackendSpec, LaunchPath, MANDATORY_PROBES, ProbeResult, ProbeStatus,
    QualificationRecord, QualificationRow, RowVerdict, SCHEMA_VERSION, UnqualifiedReason,
};

fn passing_mandatory_probes() -> BTreeMap<String, ProbeResult> {
    MANDATORY_PROBES
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                ProbeResult {
                    mandatory: true,
                    declared: "ok".to_owned(),
                    observed: "ok".to_owned(),
                    status: ProbeStatus::Pass,
                    note: None,
                },
            )
        })
        .collect()
}

fn sample_row(probes: BTreeMap<String, ProbeResult>) -> QualificationRow {
    QualificationRow {
        recipe: "opencode".to_owned(),
        recipe_version: "1.0.0".to_owned(),
        artifact_digest: "sha256:0123456789abcdef0123456789abcdef".to_owned(),
        devcroft_version: "0.0.1".to_owned(),
        backend: BackendSpec {
            kind: BackendKind::Seatbelt,
            version: "macos-15.8.3".to_owned(),
        },
        platform: "macos-arm64".to_owned(),
        launch_path: LaunchPath::AgentRun,
        auth_mode: "api-key".to_owned(),
        probes,
        object_digest: None,
    }
}

#[test]
fn embedded_qualification_record_is_valid_and_matches_docs() {
    let record = QualificationRecord::embedded().expect("embedded qualification record parses");
    assert_eq!(record.schema_version, SCHEMA_VERSION);
    assert!(record.validate_for_release().is_ok());

    let docs_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs")
        .join("agents.md");
    let docs = std::fs::read_to_string(&docs_path).unwrap();
    let start_marker = "<!-- qualification-record:start -->";
    let end_marker = "<!-- qualification-record:end -->";
    let start = docs
        .find(start_marker)
        .expect("docs/agents.md missing qualification-record:start marker")
        + start_marker.len();
    let end = docs[start..]
        .find(end_marker)
        .expect("docs/agents.md missing qualification-record:end marker")
        + start;
    // `DEVCROFT_BLESS=1` rewrites the table from the record, after
    // `scripts/gen-agent-recipes.py --bump` removed rows or a qualification
    // run added them (`add-agent-recipe-bump` design D6).
    if std::env::var_os("DEVCROFT_BLESS").is_some_and(|v| v == "1") {
        let blessed = format!(
            "{}\n{}\n{}",
            &docs[..start],
            record.render_markdown_table().trim(),
            &docs[end..]
        );
        if blessed != docs {
            std::fs::write(&docs_path, blessed).unwrap();
            eprintln!("blessed the qualification table in docs/agents.md");
        }
        return;
    }
    assert_eq!(
        docs[start..end].trim(),
        record.render_markdown_table().trim(),
        "docs/agents.md qualification table drifted from agents/qualification-record.toml"
    );
}

#[test]
fn all_mandatory_probes_passing_qualifies_and_any_skip_unknown_fail_or_drift_disqualifies() {
    let qualified = sample_row(passing_mandatory_probes());
    assert_eq!(qualified.evaluate(), RowVerdict::Qualified);

    for bad_status in [
        ProbeStatus::Skipped,
        ProbeStatus::Unknown,
        ProbeStatus::Fail,
        ProbeStatus::Drift,
    ] {
        let mut probes = passing_mandatory_probes();
        probes.get_mut("broker-route").unwrap().status = bad_status;
        if bad_status == ProbeStatus::Drift {
            probes.get_mut("broker-route").unwrap().observed = "different".to_owned();
        }
        let row = sample_row(probes);
        assert_eq!(
            row.evaluate(),
            RowVerdict::Unqualified {
                reasons: vec![UnqualifiedReason::MandatoryProbeNotPassed {
                    probe: "broker-route".to_owned(),
                    status: bad_status,
                }],
            },
            "status {bad_status} must leave row unqualified"
        );
    }

    let mut missing = passing_mandatory_probes();
    missing.remove("header-abi");
    let row_missing = sample_row(missing);
    assert_eq!(
        row_missing.evaluate(),
        RowVerdict::Unqualified {
            reasons: vec![UnqualifiedReason::MissingMandatoryProbe(
                "header-abi".to_owned(),
            )],
        }
    );
}

#[test]
fn drift_blocks_advertising_and_pass_with_mismatched_observed_is_rejected() {
    let mut probes = passing_mandatory_probes();
    probes.insert(
        "osc7501-native".to_owned(),
        ProbeResult {
            mandatory: false,
            declared: "true".to_owned(),
            observed: "false".to_owned(),
            status: ProbeStatus::Drift,
            note: None,
        },
    );
    let row = sample_row(probes);
    assert_eq!(row.evaluate(), RowVerdict::Qualified);
    assert!(!row.capability_advertised("osc7501-native"));
    assert!(row.capability_advertised("broker-route"));

    let bad_toml = r#"
schema_version = 1

[[rows]]
recipe = "opencode"
recipe_version = "1.0.0"
artifact_digest = "sha256:abcd"
devcroft_version = "0.0.1"
platform = "macos-arm64"
launch_path = "agent run"
auth_mode = "api-key"

[rows.backend]
kind = "seatbelt"
version = "macos-15.8.3"

[rows.probes.osc7501-native]
mandatory = false
declared = "true"
observed = "false"
status = "pass"
"#;
    let err = QualificationRecord::parse(bad_toml).unwrap_err();
    assert!(
        err.to_string().contains("declared") && err.to_string().contains("observed"),
        "{err}"
    );
}

#[test]
fn doctor_reports_agent_qualification_status() {
    let dir = std::path::PathBuf::from(format!("/tmp/dc-qual-doc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_devcroft"))
        .arg("doctor")
        .current_dir(&dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("agent qualification:"),
        "doctor output missing agent qualification line:\n{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_qualified_accepts_passing_row_and_refuses_skip_unknown_fail_drift_or_missing() {
    let mut record = QualificationRecord {
        schema_version: SCHEMA_VERSION,
        rows: vec![sample_row(passing_mandatory_probes())],
    };
    assert!(
        record
            .check_qualified(
                "opencode",
                "1.0.0",
                "macos-arm64",
                LaunchPath::AgentRun,
                "api-key",
            )
            .is_ok()
    );

    let missing_err = record
        .check_qualified(
            "opencode",
            "1.0.0",
            "linux-aarch64",
            LaunchPath::AgentRun,
            "api-key",
        )
        .unwrap_err();
    assert!(
        missing_err.contains("no qualification record row exists"),
        "{missing_err}"
    );

    for bad_status in [
        ProbeStatus::Skipped,
        ProbeStatus::Unknown,
        ProbeStatus::Fail,
        ProbeStatus::Drift,
    ] {
        let mut probes = passing_mandatory_probes();
        probes.get_mut("osc7501-transport").unwrap().status = bad_status;
        if bad_status == ProbeStatus::Drift {
            probes.get_mut("osc7501-transport").unwrap().observed = "different".to_owned();
        }
        record.rows[0].probes = probes;
        let err = record
            .check_qualified(
                "opencode",
                "1.0.0",
                "macos-arm64",
                LaunchPath::AgentRun,
                "api-key",
            )
            .unwrap_err();
        assert!(
            err.contains("unqualified")
                && err.contains("osc7501-transport")
                && err.contains(&bad_status.to_string()),
            "{err}"
        );
    }
}

#[test]
fn up_refuses_unqualified_embedded_recipes_and_agent_list_names_reasons() {
    let pid = std::process::id();
    let root = std::path::PathBuf::from(format!("/tmp/dc-qual-gate-{pid}"));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let xdg_cfg = root.join("xdg");
    let project = root.join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&xdg_cfg).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("devcroft.toml"),
        "[sandbox]\nname = \"qual-gate\"\n\n[env]\nprovider = \"nix\"\n\n[network]\ndefault = \"deny\"\n",
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_devcroft");
    let sha = devcroft::config::load_verified_at(&project).unwrap().sha256;
    let trust_out = std::process::Command::new(exe)
        .args(["trust", "--yes", "--sha256", &sha])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        trust_out.status.success(),
        "trust stderr: {}",
        String::from_utf8_lossy(&trust_out.stderr)
    );
    let list_out = std::process::Command::new(exe)
        .args(["agent", "list"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &xdg_cfg)
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "agent list stderr: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    let platform = QualificationRecord::current_platform();
    if platform == "macos-arm64" {
        assert!(
            list_stdout.contains("unqualified on macos-arm64")
                && list_stdout.contains("osc7501-transport"),
            "{list_stdout}"
        );
    }

    let record = QualificationRecord::embedded().expect("embedded qualification record parses");
    let embedded =
        devcroft::agent_package::embedded::load_embedded_recipes().expect("embedded recipes parse");
    for recipe in ["goose", "opencode"] {
        let up_out = std::process::Command::new(exe)
            .args(["up", "--agent", recipe])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg_cfg)
            .env("OPENAI_API_KEY", "sk-dummy-test")
            .current_dir(&project)
            .output()
            .unwrap();
        assert_eq!(
            up_out.status.code(),
            Some(2),
            "expected config refusal (exit 2) for unqualified `{recipe}`, got {:?}\nstdout:\n{}\nstderr:\n{}",
            up_out.status.code(),
            String::from_utf8_lossy(&up_out.stdout),
            String::from_utf8_lossy(&up_out.stderr)
        );
        let stderr = String::from_utf8_lossy(&up_out.stderr);
        assert!(stderr.contains("config:"), "missing config layer: {stderr}");
        // Derive the expected reason from the embedded record, not from a
        // pinned version: `gen-agent-recipes.py --bump` replaces a version
        // and drops its rows (`add-agent-recipe-bump` D6).
        let version = &embedded
            .iter()
            .find(|r| r.name == recipe)
            .expect("embedded recipe")
            .version;
        let row = record.rows.iter().find(|row| {
            row.recipe == recipe
                && &row.recipe_version == version
                && row.platform == platform
                && row.launch_path == LaunchPath::AgentRun
        });
        match row {
            Some(row) => {
                let failing: Vec<&String> = row
                    .probes
                    .iter()
                    .filter(|(_, p)| p.mandatory && p.status != ProbeStatus::Pass)
                    .map(|(name, _)| name)
                    .collect();
                assert!(
                    stderr.contains("unqualified")
                        && failing.iter().any(|name| stderr.contains(name.as_str())),
                    "expected one of {failing:?} in refusal: {stderr}"
                );
            }
            None => assert!(
                stderr.contains("no qualification record row exists"),
                "expected missing row refusal: {stderr}"
            ),
        }
        assert!(
            !home
                .join(".local/share/devcroft-artifacts/agents/objects")
                .exists(),
            "unqualified refusal must happen before any download"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// `add-agent-adhoc-resign` 3.4: a row for a recipe that re-signs its
/// artifact qualifies only with `object_digest`, which must be a SHA-256; a
/// row without it is reported unqualified naming the digest. Rows for other
/// recipes are unchanged by the field.
#[test]
fn a_re_signing_recipe_needs_object_digest_on_its_row() {
    let mut row = sample_row(passing_mandatory_probes());
    assert_eq!(row.evaluate_with(false), RowVerdict::Qualified);
    let RowVerdict::Unqualified { reasons } = row.evaluate_with(true) else {
        panic!("a re-signing recipe's row without object_digest qualified");
    };
    assert_eq!(reasons, vec![UnqualifiedReason::MissingObjectDigest]);
    assert!(reasons[0].to_string().contains("object_digest"));

    row.object_digest = Some(format!("sha256:{}", "ab".repeat(32)));
    assert_eq!(row.evaluate_with(true), RowVerdict::Qualified);
    assert_eq!(row.evaluate_with(false), RowVerdict::Qualified);

    // `evaluate` knows which embedded recipe re-signs: `claude-code` 2.1.332
    // on `macos-arm64`, and not on another platform or for another recipe.
    let mut claude = sample_row(passing_mandatory_probes());
    claude.recipe = "claude-code".to_owned();
    claude.recipe_version = "2.1.332".to_owned();
    assert_eq!(
        claude.evaluate(),
        RowVerdict::Unqualified {
            reasons: vec![UnqualifiedReason::MissingObjectDigest]
        }
    );
    let record = QualificationRecord {
        schema_version: SCHEMA_VERSION,
        rows: vec![claude.clone()],
    };
    let err = record
        .check_qualified(
            "claude-code",
            "2.1.332",
            "macos-arm64",
            LaunchPath::AgentRun,
            "api-key",
        )
        .unwrap_err();
    assert!(err.contains("missing object_digest"), "{err}");
    claude.platform = "linux-aarch64".to_owned();
    assert_eq!(claude.evaluate(), RowVerdict::Qualified);
    assert_eq!(
        sample_row(passing_mandatory_probes()).evaluate(),
        RowVerdict::Qualified
    );

    // The field round-trips through the record's TOML, and a malformed
    // digest is refused.
    let record = QualificationRecord {
        schema_version: SCHEMA_VERSION,
        rows: vec![row.clone()],
    };
    let text = toml::to_string(&record).unwrap();
    assert_eq!(QualificationRecord::parse(&text).unwrap(), record);
    let bad = text.replace(&"ab".repeat(32), "not-a-digest");
    let err = QualificationRecord::parse(&bad).unwrap_err().to_string();
    assert!(err.contains("object_digest"), "{err}");
}

/// `add-agent-adhoc-resign` D5: for a re-signing embedded recipe, `up`
/// accepts the materialized object only when its store receipt is the
/// qualified row's `object_digest`.
#[test]
fn the_re_signed_object_must_be_the_one_the_row_measured() {
    let measured = format!("sha256:{}", "ab".repeat(32));
    let other = format!("sha256:{}", "cd".repeat(32));
    let mut row = sample_row(passing_mandatory_probes());
    row.recipe = "claude-code".to_owned();
    row.recipe_version = "2.1.332".to_owned();
    row.object_digest = Some(measured.clone());
    let record = QualificationRecord {
        schema_version: SCHEMA_VERSION,
        rows: vec![row],
    };
    let check = |observed: &str| {
        record.check_object_digest(
            "claude-code",
            "2.1.332",
            "macos-arm64",
            LaunchPath::AgentRun,
            "api-key",
            observed,
        )
    };
    assert!(check(&measured).is_ok());
    let err = check(&other).unwrap_err();
    assert!(err.contains(&other) && err.contains(&measured), "{err}");

    // An unqualified row records nothing that counts.
    let mut unqualified = record.clone();
    unqualified.rows[0]
        .probes
        .get_mut("osc7501-transport")
        .unwrap()
        .status = ProbeStatus::Skipped;
    let err = unqualified
        .check_object_digest(
            "claude-code",
            "2.1.332",
            "macos-arm64",
            LaunchPath::AgentRun,
            "api-key",
            &measured,
        )
        .unwrap_err();
    assert!(err.contains("none recorded"), "{err}");
}

/// `agent run` makes `up`'s object check too (`add-agent-adhoc-resign` D5):
/// with the keeper up and the object found in the store (or rebuilt), an
/// embedded re-signing recipe whose receipt no qualified row measured is
/// refused at layer `config` before the agent starts. A user copy of the
/// same recipe isn't gated by the record (the control).
#[test]
fn agent_run_refuses_a_re_signed_object_no_row_measured() {
    use devcroft::agent_package::catalog::Catalog;
    use devcroft::agent_package::recipe::RecipeSource;
    use devcroft::agent_package::store::AgentStore;
    use devcroft::agent_package::{check_qualified_object, ensure_recorded_materialized};
    use devcroft::lifecycle::RecordedAgent;

    let resolved = Catalog::load()
        .unwrap()
        .find("claude-code", Some("2.1.332"))
        .unwrap()
        .resolve("macos-arm64", None)
        .unwrap();
    assert!(resolved.resigns());
    let dir = std::env::temp_dir().join(format!("dc-qual-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = AgentStore::open_at(dir.join("store"));
    let object_id = resolved.object_id();
    let object_dir = store.root().join(&object_id);
    let exe = object_dir
        .join("content")
        .join(&resolved.entrypoints.interactive[0]);
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, b"not the measured bytes").unwrap();
    std::fs::write(object_dir.join("complete.sha256"), "0".repeat(64)).unwrap();
    let mut recorded = RecordedAgent {
        recipe: "claude-code".to_owned(),
        requested_version: None,
        resolved_version: "2.1.332".to_owned(),
        recipe_digest: resolved.recipe_digest(),
        resolved_recipe: resolved,
        auth_mode: "api-key".to_owned(),
        source: RecipeSource::Embedded.display_label(),
        selection_provenance: "[agent]".to_owned(),
        protocol_version: 1,
        object_id,
    };

    let err = ensure_recorded_materialized(&store, &recorded, &Default::default())
        .err()
        .expect("an unmeasured re-signed object is refused");
    assert_eq!(err.layer(), "config", "{err}");
    assert!(err.to_string().contains(&"0".repeat(64)), "{err}");

    recorded.source = RecipeSource::User(dir.join("claude-code.toml")).display_label();
    check_qualified_object(&recorded, &object_dir).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
