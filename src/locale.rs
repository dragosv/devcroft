//! The session locale (`add-session-locale`): which `LANG` a sandbox's
//! sessions, hooks and services start with, resolved once at `up`.
//!
//! - **Default** `LANG=C.UTF-8`, when neither the provider nor the manifest
//!   sets `LANG` or `LC_ALL`, and only if it loads (design D1). Otherwise
//!   `LANG` stays unset, with exactly one warning (D5).
//! - **The manifest overrides it** through the keys it already has,
//!   `[env] vars` and `[env] forward`, and a value it names that doesn't load
//!   is a `config` error (D2).
//! - **The provider's value is kept unchecked**: it is the locked
//!   environment's own (D2).
//! - **Never the host's** unless `[env] forward` names it.
//!
//! "Loads" means the session's C library would accept the name (D3). On
//! macOS that is `libSystem`, which reads `/usr/share/locale/<name>`, granted
//! to every sandbox with origin `env:locale`. The Linux check (task group 4)
//! isn't implemented, so on Linux a name is "unknown": the default isn't
//! applied and a manifest value passes unchecked, each with one warning.

use std::collections::BTreeMap;
use std::path::Path;

/// The default session locale (design D1).
pub const DEFAULT: &str = "C.UTF-8";

/// Where `libSystem` reads its locale tables on macOS.
pub const MACOS_LOCALE_DIR: &str = "/usr/share/locale";

/// The environment variables that name a locale: `LANG`, `LC_ALL` and the
/// categories. A closed list, not `LC_*`: some terminals export variables
/// such as `LC_TERMINAL` that aren't locales.
pub const LOCALE_VARS: &[&str] = &[
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_ADDRESS",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_PAPER",
    "LC_TELEPHONE",
];

/// Whether `name` is one of [`LOCALE_VARS`].
pub fn is_locale_var(name: &str) -> bool {
    LOCALE_VARS.contains(&name)
}

/// The session locale `up` resolved, as `Meta` records it (design D7).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionLocale {
    /// The effective locale: `LC_ALL` when set, else `LANG`; `None` when
    /// sessions start without either.
    pub value: Option<String>,
    /// `default`, `manifest:env.vars.<VAR>`, `manifest:env.forward` or
    /// `provider:<name>`; `none` when nothing set one.
    pub source: String,
    /// Why the default wasn't applied, or why a value went unchecked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl std::fmt::Display for SessionLocale {
    /// The line `status` and `doctor` print: `C.UTF-8 (default)`, or
    /// `none (<reason>)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.value {
            Some(value) => write!(f, "{value} ({})", self.source)?,
            None => write!(f, "none")?,
        }
        match (&self.value, &self.reason) {
            (None, Some(reason)) => write!(f, " ({reason})"),
            (Some(_), Some(reason)) => write!(f, "; unchecked: {reason}"),
            _ => Ok(()),
        }
    }
}

/// Whether a locale name loads in the session's C library (design D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Loads,
    /// It doesn't, and why.
    Missing(String),
    /// devcroft can't tell, and why.
    Unknown(String),
}

/// [`Check`] for `name` in this host's session C library.
pub fn check(name: &str) -> Check {
    if cfg!(target_os = "macos") {
        check_macos(Path::new(MACOS_LOCALE_DIR), name)
    } else {
        check_unimplemented(name)
    }
}

/// `C`, `POSIX` and the empty value (which means `C`) load everywhere.
fn always_loads(name: &str) -> bool {
    matches!(name, "" | "C" | "POSIX")
}

/// macOS: `<dir>/<name>/LC_CTYPE` exists. A name is one path component, so
/// a value can't make devcroft look anywhere outside `dir`.
fn check_macos(dir: &Path, name: &str) -> Check {
    if always_loads(name) {
        return Check::Loads;
    }
    if name.contains('/') || name == "." || name == ".." || name.contains('\0') {
        return Check::Missing("it isn't a locale name".to_owned());
    }
    if dir.join(name).join("LC_CTYPE").is_file() {
        Check::Loads
    } else {
        Check::Missing(format!("{} has no `{name}`", dir.display()))
    }
}

/// Linux, until task group 4 measures its check.
fn check_unimplemented(name: &str) -> Check {
    if always_loads(name) {
        return Check::Loads;
    }
    Check::Unknown(
        "devcroft can't check a locale on Linux yet (add-session-locale task group 4)".to_owned(),
    )
}

/// The locale values the manifest supplies, with the source each is named
/// by: `[env] vars` literals, then `[env] forward` names with the host's
/// value. A forwarded name the host doesn't set is skipped, as
/// `apply_manifest_env` skips it.
pub fn manifest_values(manifest: &crate::config::Manifest) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = manifest
        .env
        .vars
        .iter()
        .filter(|(k, _)| is_locale_var(k))
        .map(|(k, v)| (k.clone(), v.clone(), format!("manifest:env.vars.{k}")))
        .collect();
    for name in manifest.env.forward.iter().filter(|k| is_locale_var(k)) {
        if let Ok(value) = std::env::var(name) {
            out.push((name.clone(), value, "manifest:env.forward".to_owned()));
        }
    }
    out
}

/// Refuse a manifest locale value that doesn't load (design D2), before
/// `up` does any work. The message is the `config` layer's.
pub fn check_manifest(manifest: &crate::config::Manifest) -> Result<(), String> {
    check_values(&manifest_values(manifest), check)
}

fn check_values(
    values: &[(String, String, String)],
    check: impl Fn(&str) -> Check,
) -> Result<(), String> {
    for (var, value, source) in values {
        if let Check::Missing(why) = check(value) {
            let whose = if source == "manifest:env.forward" {
                " (the host's value)"
            } else {
                ""
            };
            return Err(format!(
                "`{var}` = {value:?}{whose}, set by {source}, doesn't load in this \
                 sandbox's environment: {why}; name a locale the environment provides, \
                 or `C.UTF-8`"
            ));
        }
    }
    Ok(())
}

/// Resolve the session locale over the composed environment `env` (the
/// provider's, with the manifest's applied), inserting the default `LANG`
/// when it applies. `provider_env` is the provider's alone, to tell a
/// provider value from a manifest one. Prints at most one warning.
pub fn resolve(
    provider: &str,
    provider_env: &BTreeMap<String, String>,
    manifest: &crate::config::Manifest,
    env: &mut BTreeMap<String, String>,
) -> SessionLocale {
    let resolved = resolve_with(
        provider,
        provider_env,
        &manifest_values(manifest),
        env,
        check,
    );
    if let Some(warning) = warning(&resolved) {
        eprintln!("{warning}");
    }
    resolved
}

/// The one warning `resolved` calls for, if any (design D5).
fn warning(resolved: &SessionLocale) -> Option<String> {
    let reason = resolved.reason.as_deref()?;
    Some(match &resolved.value {
        None => format!(
            "devcroft: warning: session locale: {DEFAULT} doesn't load in this environment \
             ({reason}); sessions start with LANG unset, the C locale. Set [env] vars LANG \
             to a locale the environment provides."
        ),
        Some(value) => format!(
            "devcroft: warning: session locale: `{value}` from {} wasn't checked ({reason}); \
             sessions get it as written.",
            resolved.source
        ),
    })
}

fn resolve_with(
    provider: &str,
    provider_env: &BTreeMap<String, String>,
    manifest_values: &[(String, String, String)],
    env: &mut BTreeMap<String, String>,
    check: impl Fn(&str) -> Check,
) -> SessionLocale {
    // The effective value: `LC_ALL` overrides `LANG` for every category.
    let effective = |env: &BTreeMap<String, String>| {
        env.get("LC_ALL")
            .or_else(|| env.get("LANG"))
            .cloned()
            .map(|v| {
                (
                    if env.contains_key("LC_ALL") {
                        "LC_ALL"
                    } else {
                        "LANG"
                    },
                    v,
                )
            })
    };
    let from_manifest = manifest_values
        .iter()
        .find(|(var, _, _)| var == "LC_ALL")
        .or_else(|| manifest_values.iter().find(|(var, _, _)| var == "LANG"));
    if let Some((_, value, source)) = from_manifest {
        // `check_manifest` refused one that is missing; what remains loads
        // or can't be checked.
        let reason = match check(value) {
            Check::Unknown(why) => Some(why),
            _ => None,
        };
        return SessionLocale {
            value: Some(value.clone()),
            source: source.clone(),
            reason,
        };
    }
    if provider_env.contains_key("LANG") || provider_env.contains_key("LC_ALL") {
        return SessionLocale {
            value: effective(env).map(|(_, v)| v),
            source: format!("provider:{provider}"),
            reason: None,
        };
    }
    match check(DEFAULT) {
        Check::Loads => {
            env.insert("LANG".to_owned(), DEFAULT.to_owned());
            SessionLocale {
                value: Some(DEFAULT.to_owned()),
                source: "default".to_owned(),
                reason: None,
            }
        }
        Check::Missing(why) | Check::Unknown(why) => SessionLocale {
            value: None,
            source: "none".to_owned(),
            reason: Some(why),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("devcroft-locale-{}", std::process::id()));
        for name in ["C.UTF-8", "ro_RO.UTF-8"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("LC_CTYPE"), b"RuneMagB").unwrap();
        }
        dir
    }

    #[test]
    fn macos_check_reads_one_component_under_the_locale_dir() {
        let dir = fixture();
        assert_eq!(check_macos(&dir, "C.UTF-8"), Check::Loads);
        assert_eq!(check_macos(&dir, "ro_RO.UTF-8"), Check::Loads);
        assert_eq!(check_macos(&dir, "C"), Check::Loads);
        assert_eq!(check_macos(&dir, ""), Check::Loads);
        assert!(matches!(
            check_macos(&dir, "xx_YY.UTF-8"),
            Check::Missing(_)
        ));
        // A path-like value never reaches the filesystem outside `dir`.
        for bad in ["../ro_RO.UTF-8", "/etc", "..", "."] {
            assert_eq!(
                check_macos(&dir, bad),
                Check::Missing("it isn't a locale name".to_owned()),
                "{bad}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn loads_c_utf8(name: &str) -> Check {
        match name {
            "C.UTF-8" | "ro_RO.UTF-8" | "C" => Check::Loads,
            _ => Check::Missing("absent".to_owned()),
        }
    }

    #[test]
    fn the_default_applies_only_when_nothing_set_a_locale() {
        let mut env = BTreeMap::new();
        let got = resolve_with("pixi", &BTreeMap::new(), &[], &mut env, loads_c_utf8);
        assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"));
        assert_eq!(got.to_string(), "C.UTF-8 (default)");
        assert_eq!(warning(&got), None);

        // The provider's value is kept, unchecked, and nothing is added.
        let provider = BTreeMap::from([("LANG".to_owned(), "xx_YY.UTF-8".to_owned())]);
        let mut env = provider.clone();
        let got = resolve_with("nix", &provider, &[], &mut env, loads_c_utf8);
        assert_eq!(env, provider);
        assert_eq!(got.to_string(), "xx_YY.UTF-8 (provider:nix)");

        // An `LC_*` category alone keeps the default `LANG` beneath it.
        let values = [(
            "LC_COLLATE".to_owned(),
            "ro_RO.UTF-8".to_owned(),
            "manifest:env.vars.LC_COLLATE".to_owned(),
        )];
        let mut env = BTreeMap::from([("LC_COLLATE".to_owned(), "ro_RO.UTF-8".to_owned())]);
        let got = resolve_with("pixi", &BTreeMap::new(), &values, &mut env, loads_c_utf8);
        assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"));
        assert_eq!(got.source, "default");
    }

    #[test]
    fn a_manifest_value_overrides_and_lc_all_wins() {
        let values = [
            (
                "LANG".to_owned(),
                "ro_RO.UTF-8".to_owned(),
                "manifest:env.vars.LANG".to_owned(),
            ),
            (
                "LC_ALL".to_owned(),
                "C.UTF-8".to_owned(),
                "manifest:env.forward".to_owned(),
            ),
        ];
        let mut env = BTreeMap::new();
        let got = resolve_with("pixi", &BTreeMap::new(), &values, &mut env, loads_c_utf8);
        assert_eq!(got.to_string(), "C.UTF-8 (manifest:env.forward)");
        assert!(env.is_empty(), "the manifest's values are already in env");
    }

    #[test]
    fn a_missing_manifest_value_is_refused_and_named() {
        let values = [(
            "LANG".to_owned(),
            "xx_YY.UTF-8".to_owned(),
            "manifest:env.vars.LANG".to_owned(),
        )];
        let err = check_values(&values, loads_c_utf8).unwrap_err();
        assert!(err.contains("`LANG` = \"xx_YY.UTF-8\""), "{err}");
        assert!(err.contains("manifest:env.vars.LANG"), "{err}");

        let forwarded = [(
            "LANG".to_owned(),
            "xx_YY.UTF-8".to_owned(),
            "manifest:env.forward".to_owned(),
        )];
        let err = check_values(&forwarded, loads_c_utf8).unwrap_err();
        assert!(err.contains("the host's value"), "{err}");
        assert!(check_values(&values, |_| Check::Unknown("linux".into())).is_ok());
    }

    #[test]
    fn a_default_that_does_not_load_leaves_lang_unset_with_one_warning() {
        let mut env = BTreeMap::new();
        let got = resolve_with("pixi", &BTreeMap::new(), &[], &mut env, |_| {
            Check::Unknown("no check".to_owned())
        });
        assert!(env.is_empty());
        assert_eq!(got.to_string(), "none (no check)");
        let line = warning(&got).unwrap();
        assert!(
            line.starts_with("devcroft: warning: session locale: C.UTF-8"),
            "{line}"
        );
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn locale_vars_are_a_closed_list() {
        assert!(is_locale_var("LANG"));
        assert!(is_locale_var("LC_CTYPE"));
        assert!(!is_locale_var("LC_TERMINAL"));
        assert!(!is_locale_var("TERM"));
    }
}
