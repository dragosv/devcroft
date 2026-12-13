//! Versioned agent qualification record (`add-agent-packages` 0.5).
//!
//! Reads the single source of truth embedded at
//! `agents/qualification-record.toml` so `agent list`, `doctor`, the CI
//! release gate and `docs/agents.md` never drift apart. Every mandatory probe
//! must run and pass (with `declared == observed`) for a row to qualify; any
//! skipped or unknown mandatory probe leaves the row unqualified.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Schema version expected by this build of devcroft.
pub const SCHEMA_VERSION: u32 = 1;

/// Embedded TOML qualification record shipped with the crate.
pub const EMBEDDED_RECORD_TOML: &str = include_str!("../agents/qualification-record.toml");

/// Mandatory probes every qualified `(recipe, version, platform, launch_path, auth_mode)` row
/// must run and pass.
pub const MANDATORY_PROBES: &[&str] = &[
    "artifact-integrity",
    "header-abi",
    "readonly-object",
    "path-unchanged",
    "sandbox-exec",
    "broker-route",
    "workspace-edit-test",
    "osc7501-transport",
];

/// Parsed and validated qualification record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualificationRecord {
    /// Record schema version (must equal [`SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Individual qualification measurements.
    #[serde(default)]
    pub rows: Vec<QualificationRow>,
}

/// One measured qualification row keyed by artifact, devcroft, backend, platform, launch path and auth mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualificationRow {
    /// Recipe identifier (for example `"opencode"`).
    pub recipe: String,
    /// Recipe version string.
    pub recipe_version: String,
    /// SHA-256 digest of the published artifact(s).
    pub artifact_digest: String,
    /// For a recipe that re-signs its artifact (`macos_signature`,
    /// `add-agent-adhoc-resign` D5): the store receipt's digest of the
    /// re-signed object, `sha256:<hex>`. Required on such a row; a row
    /// without it doesn't qualify that recipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_digest: Option<String>,
    /// devcroft crate/binary version that produced this measurement.
    pub devcroft_version: String,
    /// Enforcement backend and its observed version (Landlock ABI or macOS version).
    pub backend: BackendSpec,
    /// Target platform key (for example `"macos-arm64"` or `"linux-aarch64"`).
    pub platform: String,
    /// Entrypoint path (`"agent run"` or `"agent acp"`).
    pub launch_path: LaunchPath,
    /// Authentication mode exercised (`"api-key"`, `"login"`, etc.).
    pub auth_mode: String,
    /// Probe results keyed by probe name.
    #[serde(default)]
    pub probes: BTreeMap<String, ProbeResult>,
}

/// Backend type and version observed during qualification.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct BackendSpec {
    /// Enforcement mechanism (`landlock` or `seatbelt`).
    pub kind: BackendKind,
    /// Backend/kernel version string (for example `"abi-5"` or `"macos-15.8.3"`).
    pub version: String,
}

/// Kernel sandboxing backend kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// Linux Landlock LSM.
    Landlock,
    /// macOS Seatbelt sandbox.
    Seatbelt,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Landlock => f.write_str("landlock"),
            Self::Seatbelt => f.write_str("seatbelt"),
        }
    }
}

/// Agent launch path measured by a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub enum LaunchPath {
    /// Interactive CLI terminal launch (`devcroft agent run`).
    #[serde(rename = "agent run")]
    AgentRun,
    /// Editor ACP stream launch (`devcroft agent acp`).
    #[serde(rename = "agent acp")]
    AgentAcp,
}

impl fmt::Display for LaunchPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AgentRun => f.write_str("agent run"),
            Self::AgentAcp => f.write_str("agent acp"),
        }
    }
}

/// Outcome of comparing a recipe's declaration against a real probe observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeStatus {
    /// Probe ran, succeeded, and agreed with what the recipe declared.
    Pass,
    /// Probe ran and failed.
    Fail,
    /// Declared capability and observed behaviour disagreed.
    Drift,
    /// Probe did not run on this host.
    Skipped,
    /// No probe exists for this capability or outcome could not be determined.
    Unknown,
}

impl fmt::Display for ProbeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pass => f.write_str("pass"),
            Self::Fail => f.write_str("fail"),
            Self::Drift => f.write_str("drift"),
            Self::Skipped => f.write_str("skipped"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Recorded result for one probe on a [`QualificationRow`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// Whether passing this probe is required for overall row qualification.
    pub mandatory: bool,
    /// Value/expectation declared by the recipe.
    pub declared: String,
    /// Value/behaviour observed by the probe.
    pub observed: String,
    /// Verdict status (`pass`, `fail`, `drift`, `skipped`, `unknown`).
    pub status: ProbeStatus,
    /// Optional human-readable measurement detail.
    #[serde(default)]
    pub note: Option<String>,
}

/// Qualification decision for a [`QualificationRow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowVerdict {
    /// Every mandatory probe ran, passed, and matched its declaration.
    Qualified,
    /// One or more mandatory probes were missing or did not pass.
    Unqualified {
        /// Reasons preventing qualification.
        reasons: Vec<UnqualifiedReason>,
    },
}

/// Why a [`QualificationRow`] failed to qualify.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnqualifiedReason {
    /// A required probe is absent from the row.
    MissingMandatoryProbe(String),
    /// The recipe re-signs its artifact on this platform and the row has no
    /// `object_digest` for the re-signed object.
    MissingObjectDigest,
    /// A mandatory probe recorded a status other than [`ProbeStatus::Pass`].
    MandatoryProbeNotPassed {
        /// Name of the probe.
        probe: String,
        /// Non-passing status recorded on the row.
        status: ProbeStatus,
    },
}

impl fmt::Display for UnqualifiedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingMandatoryProbe(name) => write!(f, "missing mandatory probe {name}"),
            Self::MissingObjectDigest => f.write_str(
                "missing object_digest: the recipe re-signs its artifact (macos_signature), \
                 so the row must record the re-signed object's digest",
            ),
            Self::MandatoryProbeNotPassed { probe, status } => {
                write!(f, "mandatory probe {probe} has status {status}")
            }
        }
    }
}

/// Error returned when parsing or validating a qualification record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualificationError {
    message: String,
}

impl QualificationError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for QualificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for QualificationError {}

type RowKey = (
    String,
    String,
    String,
    String,
    BackendSpec,
    String,
    LaunchPath,
    String,
);

impl QualificationRecord {
    /// Parses and validates a qualification record TOML string.
    pub fn parse(toml_text: &str) -> Result<Self, QualificationError> {
        let record: Self = toml::from_str(toml_text)
            .map_err(|e| QualificationError::new(format!("invalid qualification TOML: {e}")))?;
        record.validate_structure()?;
        Ok(record)
    }

    /// Loads and validates the embedded [`EMBEDDED_RECORD_TOML`].
    pub fn embedded() -> Result<Self, QualificationError> {
        Self::parse(EMBEDDED_RECORD_TOML)
    }

    /// Returns the canonical platform identifier for the current compilation target.
    pub const fn current_platform() -> &'static str {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            "macos-arm64"
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            "macos-x86_64"
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            "linux-aarch64"
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            "linux-x86_64"
        }
        #[cfg(not(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64"),
        )))]
        {
            "unknown"
        }
    }

    fn validate_structure(&self) -> Result<(), QualificationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(QualificationError::new(format!(
                "unsupported schema_version {}: expected {SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        let mut seen = BTreeSet::new();
        for (idx, row) in self.rows.iter().enumerate() {
            for (field, val) in [
                ("recipe", row.recipe.as_str()),
                ("recipe_version", row.recipe_version.as_str()),
                ("artifact_digest", row.artifact_digest.as_str()),
                ("devcroft_version", row.devcroft_version.as_str()),
                ("backend.version", row.backend.version.as_str()),
                ("platform", row.platform.as_str()),
                ("auth_mode", row.auth_mode.as_str()),
            ] {
                if val.trim().is_empty() {
                    return Err(QualificationError::new(format!(
                        "row {idx}: {field} must not be empty"
                    )));
                }
            }
            let key: RowKey = (
                row.recipe.clone(),
                row.recipe_version.clone(),
                row.artifact_digest.clone(),
                row.devcroft_version.clone(),
                row.backend.clone(),
                row.platform.clone(),
                row.launch_path,
                row.auth_mode.clone(),
            );
            if let Some(d) = &row.object_digest {
                let hex = d.strip_prefix("sha256:").unwrap_or_default();
                if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(QualificationError::new(format!(
                        "row {idx}: object_digest {d:?} must be sha256:<64 hex>"
                    )));
                }
            }
            if !seen.insert(key) {
                return Err(QualificationError::new(format!(
                    "row {idx}: duplicate qualification row for {} {} on {} ({}, {})",
                    row.recipe, row.recipe_version, row.platform, row.launch_path, row.auth_mode
                )));
            }
            for (probe_name, result) in &row.probes {
                if MANDATORY_PROBES.contains(&probe_name.as_str()) && !result.mandatory {
                    return Err(QualificationError::new(format!(
                        "row {idx}: built-in mandatory probe {probe_name:?} cannot set mandatory = false"
                    )));
                }
                if result.status == ProbeStatus::Pass && result.declared != result.observed {
                    return Err(QualificationError::new(format!(
                        "row {idx}: probe {probe_name:?} has status pass but declared {:?} != observed {:?} (must be drift or fail)",
                        result.declared, result.observed
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validates that a specific `(recipe, version, platform, launch_path, auth_mode)`
    /// combination has at least one matching row in this record and that at least
    /// one matching row passes all mandatory probes.
    ///
    /// Used by `up` to refuse unqualified embedded recipes at layer `config`
    /// before tearing down an existing sandbox or downloading artifacts
    /// (`add-agent-packages` 0.5).
    pub fn check_qualified(
        &self,
        recipe: &str,
        version: &str,
        platform: &str,
        launch_path: LaunchPath,
        auth_mode: &str,
    ) -> Result<(), String> {
        let matching: Vec<&QualificationRow> = self
            .rows
            .iter()
            .filter(|row| {
                row.recipe == recipe
                    && row.recipe_version == version
                    && row.platform == platform
                    && row.launch_path == launch_path
                    && row.auth_mode == auth_mode
            })
            .collect();

        if matching.is_empty() {
            return Err(format!(
                "embedded recipe `{recipe}` {version} is not qualified on {platform} (launch `{launch_path}`, auth `{auth_mode}`): no qualification record row exists"
            ));
        }

        if matching
            .iter()
            .any(|row| matches!(row.evaluate(), RowVerdict::Qualified))
        {
            return Ok(());
        }

        let reasons: Vec<String> = matching
            .iter()
            .filter_map(|row| match row.evaluate() {
                RowVerdict::Qualified => None,
                RowVerdict::Unqualified { reasons } => Some(
                    reasons
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; "),
                ),
            })
            .collect();
        let joined = reasons.join(" | ");
        Err(format!(
            "embedded recipe `{recipe}` {version} is unqualified on {platform} (launch `{launch_path}`, auth `{auth_mode}`): {joined}"
        ))
    }

    /// For an embedded recipe that re-signs its artifact: checks that a
    /// qualified row for this key records `object_digest` equal to
    /// `observed`, the store receipt of the object just materialized
    /// (`add-agent-adhoc-resign` D5). A row qualifies the bytes it measured,
    /// so a re-signed object that differs from them (a signer change, a stale
    /// row) is refused.
    pub fn check_object_digest(
        &self,
        recipe: &str,
        version: &str,
        platform: &str,
        launch_path: LaunchPath,
        auth_mode: &str,
        observed: &str,
    ) -> Result<(), String> {
        let recorded: Vec<&str> = self
            .rows
            .iter()
            .filter(|row| {
                row.recipe == recipe
                    && row.recipe_version == version
                    && row.platform == platform
                    && row.launch_path == launch_path
                    && row.auth_mode == auth_mode
                    && matches!(row.evaluate(), RowVerdict::Qualified)
            })
            .filter_map(|row| row.object_digest.as_deref())
            .collect();
        if recorded.contains(&observed) {
            return Ok(());
        }
        Err(format!(
            "embedded recipe `{recipe}` {version} on {platform}: the re-signed object's digest \
             {observed} is not the one its qualification row measured ({})",
            if recorded.is_empty() {
                "none recorded".to_owned()
            } else {
                recorded.join(", ")
            }
        ))
    }

    /// Validates the record for CI/release gating, returning all human-readable
    /// violations if any row fails structural checks.
    pub fn validate_for_release(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if let Err(e) = self.validate_structure() {
            errors.push(e.to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Deterministic Markdown rendering kept in sync with `docs/agents.md`.
    pub fn render_markdown_table(&self) -> String {
        if self.rows.is_empty() {
            return "No recipes are qualified yet in `agents/qualification-record.toml` (schema v1).".to_owned();
        }
        let mut out = String::from(
            "| Recipe | Version | Artifact digest | devcroft | Backend | Platform | Launch | Auth | Verdict | Non-passing probes |\n\
             |---|---|---|---|---|---|---|---|---|---|\n",
        );
        for row in &self.rows {
            let (verdict, issues) = match row.evaluate() {
                RowVerdict::Qualified => ("qualified".to_owned(), "—".to_owned()),
                RowVerdict::Unqualified { reasons } => {
                    let joined: Vec<String> = reasons.iter().map(ToString::to_string).collect();
                    ("unqualified".to_owned(), joined.join("; "))
                }
            };
            let short_digest: String = row.artifact_digest.chars().take(12).collect();
            out.push_str(&format!(
                "| {} | {} | `{}` | {} | {} {} | {} | `{}` | `{}` | {} | {} |\n",
                row.recipe,
                row.recipe_version,
                short_digest,
                row.devcroft_version,
                row.backend.kind,
                row.backend.version,
                row.platform,
                row.launch_path,
                row.auth_mode,
                verdict,
                issues,
            ));
        }
        out.trim_end().to_owned()
    }
}

/// Whether the embedded recipe `recipe` `version` re-signs its artifact on
/// `platform`. Only embedded recipes are gated by the record.
fn embedded_recipe_resigns(recipe: &str, version: &str, platform: &str) -> bool {
    static RESIGNING: std::sync::OnceLock<BTreeSet<(String, String, String)>> =
        std::sync::OnceLock::new();
    RESIGNING
        .get_or_init(|| {
            let recipes =
                crate::agent_package::embedded::load_embedded_recipes().unwrap_or_default();
            recipes
                .iter()
                .flat_map(|r| {
                    r.resigned_platforms()
                        .into_iter()
                        .map(|p| (r.name.clone(), r.version.clone(), p.to_owned()))
                })
                .collect()
        })
        .contains(&(recipe.to_owned(), version.to_owned(), platform.to_owned()))
}

impl QualificationRow {
    /// Evaluates whether every mandatory probe ran, passed, and matched its
    /// declaration, and, when the embedded recipe re-signs its artifact on
    /// this row's platform, whether the row records `object_digest`.
    pub fn evaluate(&self) -> RowVerdict {
        self.evaluate_with(embedded_recipe_resigns(
            &self.recipe,
            &self.recipe_version,
            &self.platform,
        ))
    }

    /// [`Self::evaluate`] with whether the recipe re-signs given explicitly.
    pub fn evaluate_with(&self, resigns: bool) -> RowVerdict {
        let mut reasons = Vec::new();
        if resigns && self.object_digest.is_none() {
            reasons.push(UnqualifiedReason::MissingObjectDigest);
        }
        let mut checked = BTreeSet::new();

        for &name in MANDATORY_PROBES {
            checked.insert(name);
            match self.probes.get(name) {
                None => reasons.push(UnqualifiedReason::MissingMandatoryProbe(name.to_owned())),
                Some(res) if res.status != ProbeStatus::Pass => {
                    reasons.push(UnqualifiedReason::MandatoryProbeNotPassed {
                        probe: name.to_owned(),
                        status: res.status,
                    });
                }
                Some(res) if res.declared != res.observed => {
                    reasons.push(UnqualifiedReason::MandatoryProbeNotPassed {
                        probe: name.to_owned(),
                        status: ProbeStatus::Drift,
                    });
                }
                Some(_) => {}
            }
        }

        for (name, res) in &self.probes {
            if !res.mandatory || checked.contains(name.as_str()) {
                continue;
            }
            if res.status != ProbeStatus::Pass {
                reasons.push(UnqualifiedReason::MandatoryProbeNotPassed {
                    probe: name.clone(),
                    status: res.status,
                });
            } else if res.declared != res.observed {
                reasons.push(UnqualifiedReason::MandatoryProbeNotPassed {
                    probe: name.clone(),
                    status: ProbeStatus::Drift,
                });
            }
        }

        if reasons.is_empty() {
            RowVerdict::Qualified
        } else {
            RowVerdict::Unqualified { reasons }
        }
    }

    /// Returns `true` only when `probe` exists, passed, and `declared == observed`.
    pub fn capability_advertised(&self, probe: &str) -> bool {
        self.probes
            .get(probe)
            .is_some_and(|p| p.status == ProbeStatus::Pass && p.declared == p.observed)
    }
}
