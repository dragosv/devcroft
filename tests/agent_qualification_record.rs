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
    }
}

#[test]
fn embedded_qualification_record_is_valid_and_matches_docs() {
    let record = QualificationRecord::embedded().expect("embedded qualification record parses");
    assert_eq!(record.schema_version, SCHEMA_VERSION);
    assert!(record.validate_for_release().is_ok());

    let docs = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("docs")
            .join("agents.md"),
    )
    .unwrap();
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
