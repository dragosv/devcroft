use super::{ConfigError, Env, Warning};
use crate::paths::has_traversal;

/// Known sections and, for each, its known field names. `env.vars` is
/// deliberately absent from `env`'s field list — it is a free-form table
/// of user-chosen names and is never schema-checked.
const SECTIONS: &[(&str, &[&str])] = &[
    ("sandbox", &["name", "isolation"]),
    (
        "env",
        &[
            "provider",
            "vars",
            "forward",
            "require_native_apple_evidence",
            "pixi",
        ],
    ),
    ("runtime", &["generation"]),
    ("identity", &["user", "mode"]),
    (
        "network",
        &["default", "allow", "ports", "loopback", "services", "brew"],
    ),
    ("ssh", &["forward_agent"]),
    ("hooks", &["post_create", "post_start"]),
    ("provisioning", &["network"]),
];

pub fn check_unknown_keys(table: &toml::Table) -> Result<(), ConfigError> {
    let section_names: Vec<&str> = SECTIONS.iter().map(|(name, _)| *name).collect();

    for (key, value) in table {
        let Some((_, fields)) = SECTIONS.iter().find(|(name, _)| *name == key.as_str()) else {
            return Err(ConfigError::UnknownKey {
                path: key.clone(),
                suggestion: closest(key, &section_names),
            });
        };

        // `env.vars` holds arbitrary user-chosen keys; only the section's
        // own two field names (`provider`, `vars`) are schema-checked.
        // `env.pixi` is a closed table, checked here so a typo gets the
        // same suggestion every other unknown key does.
        if key == "env" {
            if let Some(pixi) = value.get("pixi").and_then(|v| v.as_table()) {
                const PIXI_FIELDS: &[&str] = &["manifest", "environment", "macos_sdk"];
                for field in pixi.keys() {
                    if !PIXI_FIELDS.contains(&field.as_str()) {
                        return Err(ConfigError::UnknownKey {
                            path: format!("env.pixi.{field}"),
                            suggestion: closest(field, PIXI_FIELDS),
                        });
                    }
                }
            }
            continue;
        }

        if let Some(sub) = value.as_table() {
            for sub_key in sub.keys() {
                if !fields.contains(&sub_key.as_str()) {
                    return Err(ConfigError::UnknownKey {
                        path: format!("{key}.{sub_key}"),
                        suggestion: closest(sub_key, fields),
                    });
                }
            }
            // `network.services.<name>` is keyed by the user's service
            // names, so only each entry's own fields are schema-checked,
            // one level further down than everything else.
            if key == "provisioning"
                && let Some(network) = sub.get("network").and_then(|v| v.as_table())
            {
                const PROVISIONING_NETWORK: &[&str] = &["allow"];
                for field in network.keys() {
                    if !PROVISIONING_NETWORK.contains(&field.as_str()) {
                        return Err(ConfigError::UnknownKey {
                            path: format!("provisioning.network.{field}"),
                            suggestion: closest(field, PROVISIONING_NETWORK),
                        });
                    }
                }
            }
            if key == "network"
                && let Some(services) = sub.get("services").and_then(|v| v.as_table())
            {
                const SERVICE_FIELDS: &[&str] = &["port", "var", "expose"];
                for (name, entry) in services {
                    let Some(entry) = entry.as_table() else {
                        continue;
                    };
                    for field in entry.keys() {
                        if !SERVICE_FIELDS.contains(&field.as_str()) {
                            return Err(ConfigError::UnknownKey {
                                path: format!("network.services.{name}.{field}"),
                                suggestion: closest(field, SERVICE_FIELDS),
                            });
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

pub fn collect_warnings(env: &Env, warnings: &mut Vec<Warning>) {
    if env.vars.values().any(|v| v.contains('$')) {
        warnings.push(Warning::NoInterpolation);
    }
}

/// One name cannot both be given a literal and take the host's value.
pub fn check_env(env: &Env) -> Result<(), ConfigError> {
    check_env_for_os(env, cfg!(target_os = "macos"))
}

pub(super) fn check_env_for_os(env: &Env, is_macos: bool) -> Result<(), ConfigError> {
    for name in &env.forward {
        if env.vars.contains_key(name) {
            return Err(ConfigError::EnvVarBothSetAndForwarded { name: name.clone() });
        }
    }
    // Only the swift provider has an evidence scan for this key to gate.
    // Set for any other provider it would do nothing, and a key that does
    // nothing in a committed manifest misleads its next reader.
    if env.require_native_apple_evidence && env.provider != "swift" {
        return Err(ConfigError::KeyRequiresProvider {
            key: "env.require_native_apple_evidence",
            provider: "swift",
            actual: env.provider.clone(),
        });
    }
    if env.pixi.is_some() && env.provider != "pixi" {
        return Err(ConfigError::KeyRequiresProvider {
            key: "env.pixi",
            provider: "pixi",
            actual: env.provider.clone(),
        });
    }
    if let Some(selection) = &env.pixi {
        if let Some(manifest) = &selection.manifest
            && (manifest.is_empty()
                || manifest.starts_with('/')
                || manifest.contains('\0')
                || has_traversal(manifest))
        {
            return Err(ConfigError::InvalidValue {
                key: "env.pixi.manifest",
                value: manifest.clone(),
                reason: "must be a relative path inside the project",
            });
        }
        if let Some(environment) = &selection.environment
            && (environment.is_empty()
                || !environment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            return Err(ConfigError::InvalidValue {
                key: "env.pixi.environment",
                value: environment.clone(),
                reason: "must be a pixi environment name (letters, digits, `-`, `_`)",
            });
        }
        if let Some(sdk) = &selection.macos_sdk {
            if let super::MacosSdkSelector::Version(ver) = sdk
                && (ver.is_empty()
                    || ver.starts_with('.')
                    || ver.ends_with('.')
                    || ver.contains("..")
                    || !ver.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            {
                return Err(ConfigError::InvalidValue {
                    key: "env.pixi.macos_sdk",
                    value: ver.clone(),
                    reason: "must be a boolean or a numeric macOS SDK version string such as \"15.2\"",
                });
            }
            if sdk.is_enabled() && !is_macos {
                return Err(ConfigError::InvalidValue {
                    key: "env.pixi.macos_sdk",
                    value: sdk.display_value().to_owned(),
                    reason: "is only supported on macOS hosts (cannot enable on a non-macOS host)",
                });
            }
        }
    }
    Ok(())
}

pub(super) fn closest(key: &str, candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .map(|c| (*c, edit_distance(key, c)))
        .filter(|(_, distance)| *distance <= max_distance(key.len()))
        .min_by_key(|(_, distance)| *distance)
        .map(|(c, _)| c.to_string())
}

fn max_distance(len: usize) -> usize {
    (len / 2).clamp(1, 3)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();

    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        prev = cur;
    }

    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_distance_basic() {
        assert_eq!(edit_distance("name", "name"), 0);
        assert_eq!(edit_distance("nmae", "name"), 2);
        assert_eq!(edit_distance("netwrk", "network"), 1);
    }
}
