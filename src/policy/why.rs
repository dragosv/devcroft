//! `devcroft why`: explain a single ALLOWED/DENIED decision.
//!
//! Under own-policy-baseline this delegated the filesystem verdict to
//! `nono why`, since enforcement went through an external backend devcroft
//! didn't fully control. `use-nono-library` removed that: self-restriction
//! is now a pure `CapabilitySet` application of exactly what
//! `CompiledPolicy` records, with no group injection and no backend
//! process to ask. `why` is therefore a pure function again — devcroft's
//! own compiled rules *are* the verdict, not just the origin attribution
//! for someone else's verdict.

use super::{AnnotatedValue, CompiledPolicy, Origin};
use crate::paths::is_within;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Read,
    Write,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    pub allowed: bool,
    /// The devcroft rule responsible. `None` only when denied and nothing
    /// grants the path at all — distinct from a rule actively denying it
    /// (policy spec's "Ungranted path is distinguished from a denied
    /// one" scenario). Under the library-based process tier this is the
    /// only way to be denied with no origin: there is no backend group
    /// left that could grant something outside devcroft's own rules.
    pub origin: Option<Origin>,
    pub detail: String,
}

/// Explain whether `op` on `path` would be allowed. Deny rules always win
/// (`filesystem_deny`, matching the "baseline denials always win"
/// invariant); among allow-shaped rules, `filesystem.allow` grants both
/// read and write, `filesystem.read` grants read only.
pub fn why_path(compiled: &CompiledPolicy, path: &str, op: Op) -> Explanation {
    if cfg!(target_os = "macos") {
        let path = std::path::Path::new(path);
        let canonical = path
            .strip_prefix("/tmp")
            .map(|tail| std::path::Path::new("/private/tmp").join(tail));
        let path = canonical.as_deref().unwrap_or(path);
        if path.starts_with(crate::runtime::local_temp::parent())
            && !compiled
                .local_temp
                .as_ref()
                .is_some_and(|own| path.starts_with(own))
        {
            return Explanation {
                allowed: false,
                origin: Some(Origin::Baseline),
                detail: "denied by baseline (another sandbox's temp tree)".to_owned(),
            };
        }
    }
    if let Some(rule) = matching(&compiled.filesystem_mask, path) {
        return Explanation {
            allowed: false,
            detail: format!(
                "denied by rule {} (manifest/checkout-id protection)",
                rule.origin
            ),
            origin: Some(rule.origin.clone()),
        };
    }
    if matches!(op, Op::Write | Op::ReadWrite)
        && let Some(rule) = matching(&compiled.filesystem_readonly_protect, path)
    {
        return Explanation {
            allowed: false,
            detail: format!(
                "denied by rule {} (untrusted Git protection, read-only)",
                rule.origin
            ),
            origin: Some(rule.origin.clone()),
        };
    }
    if let Some(rule) = matching(&compiled.filesystem_deny, path) {
        return Explanation {
            allowed: false,
            detail: format!("denied by rule {}", rule.origin),
            origin: Some(rule.origin.clone()),
        };
    }
    if matches!(op, Op::Write | Op::ReadWrite)
        && let Some(rule) = matching(&compiled.filesystem_write_deny, path)
        && matching(&compiled.filesystem_write_except, path).is_none()
    {
        return Explanation {
            allowed: false,
            detail: format!("denied by rule {} (read-only)", rule.origin),
            origin: Some(rule.origin.clone()),
        };
    }
    let allow = if matches!(op, Op::Write | Op::ReadWrite) {
        matching(&compiled.filesystem_allow, path)
    } else {
        matching(&compiled.filesystem_allow, path)
            .or_else(|| matching(&compiled.filesystem_read, path))
    };
    match allow {
        Some(rule) => Explanation {
            allowed: true,
            detail: format!("allowed by rule {}", rule.origin),
            origin: Some(rule.origin.clone()),
        },
        None => namespace_entry(compiled, path, op).unwrap_or(Explanation {
            allowed: false,
            origin: None,
            detail: "denied: not granted by any rule".to_string(),
        }),
    }
}

/// A Linux view puts the base names at `/bin` and `/usr/bin` as links, so
/// `/bin/sh` is readable though no rule names it: its target's rule decides.
fn namespace_entry(compiled: &CompiledPolicy, path: &str, op: Op) -> Option<Explanation> {
    if !cfg!(target_os = "linux") || op != Op::Read {
        return None;
    }
    let provenance = &compiled
        .base_runtime
        .as_ref()?
        .entries
        .iter()
        .find(|e| e.lookup == path)?
        .provenance;
    let rule = matching(&compiled.filesystem_read, provenance.path()?)?;
    Some(Explanation {
        allowed: true,
        detail: format!(
            "allowed by rule {} (the view's link to {provenance})",
            rule.origin
        ),
        origin: Some(rule.origin.clone()),
    })
}

/// Explain whether outbound access to `host` would be allowed.
///
/// Delegates the actual decision to `nono::HostFilter` — the same type
/// `proxy::server` evaluates every real connection against
/// (`add-egress-proxy`) — rather than a hand-rolled equality check, so
/// `why` cannot drift from what the proxy will actually do: wildcard
/// suffix entries (`*.example.com`), the hardcoded cloud-metadata deny
/// list, and case/IDNA normalization all apply here exactly as they do
/// live. What `why` cannot reproduce is the link-local/DNS-rebinding
/// check, which needs a real resolution this static command never
/// performs — called with an empty resolved-IP list, which is honest
/// about that gap rather than pretending to check something it can't.
///
/// Before this change, `network.allow` compiled to a rule here that this
/// function could name but that nothing downstream actually enforced
/// (design.md's own recorded history). That gap is what `add-egress-proxy`
/// closes; this function's shape is unchanged, but its answer is now true.
pub fn why_host(compiled: &CompiledPolicy, host: &str) -> Explanation {
    if !compiled.network_block {
        return Explanation {
            allowed: true,
            origin: Some(Origin::Manifest("network.default")),
            detail: "allowed by rule manifest:network.default".to_string(),
        };
    }
    let allow: Vec<String> = compiled
        .network_allow_domain
        .iter()
        .map(|d| d.value.clone())
        .collect();
    let filter = nono::HostFilter::new_strict(&allow);
    match filter.check_host(host, &[]) {
        result if result.is_allowed() => {
            // `check_host` doesn't say *which* allowlist entry matched,
            // only that one did — find it again for attribution. Exact
            // match first (the common case), then the wildcard suffix
            // whose stripped form is a suffix of `host`, matching
            // `HostFilter::new`'s own `*.` convention.
            let rule = compiled
                .network_allow_domain
                .iter()
                .find(|d| d.value.eq_ignore_ascii_case(host))
                .or_else(|| {
                    compiled.network_allow_domain.iter().find(|d| {
                        d.value
                            .strip_prefix('*')
                            .is_some_and(|suffix| host.to_ascii_lowercase().ends_with(suffix))
                    })
                });
            // Every rule that names the host exactly, so a host both the
            // manifest and `brew:network` allow names both.
            let mut exact: Vec<String> = Vec::new();
            for d in &compiled.network_allow_domain {
                let origin = d.origin.to_string();
                if d.value.eq_ignore_ascii_case(host) && !exact.contains(&origin) {
                    exact.push(origin);
                }
            }
            match rule {
                Some(rule) if exact.len() > 1 => Explanation {
                    allowed: true,
                    origin: Some(rule.origin.clone()),
                    detail: format!("allowed by rules {}", exact.join(", ")),
                },
                Some(rule) => Explanation {
                    allowed: true,
                    origin: Some(rule.origin.clone()),
                    detail: format!("allowed by rule {}", rule.origin),
                },
                // Reachable when `network.allow` is empty and the filter
                // is non-strict-allow — doesn't happen via `new_strict`
                // (empty means deny), kept only so this match is total
                // rather than panicking on a library behavior change.
                None => Explanation {
                    allowed: true,
                    origin: None,
                    detail: "allowed by the egress proxy's host filter".to_string(),
                },
            }
        }
        result => {
            if let Some(na) = compiled.not_applied.iter().find(|na| {
                na.hosts.iter().any(|h| {
                    h.eq_ignore_ascii_case(host)
                        || h.strip_prefix('*')
                            .is_some_and(|suffix| host.to_ascii_lowercase().ends_with(suffix))
                })
            }) {
                return Explanation {
                    allowed: false,
                    origin: Some(na.origin.clone()),
                    detail: format!(
                        "denied: {} was not applied (untrusted manifest; run `devcroft trust`)",
                        na.origin
                    ),
                };
            }
            Explanation {
                allowed: false,
                origin: Some(Origin::Manifest("network.default")),
                detail: format!(
                    "denied by rule manifest:network.default ({})",
                    result.reason()
                ),
            }
        }
    }
}

/// [`why_path`] for an absolute path, as the backend decides it: every rule
/// resolved first, `.`-rooted against `project_root` and `~`-rooted against
/// `home`, the way `up` resolves them before restricting. `why_path`
/// compares written forms, and no written rule is an absolute path inside
/// the project, so an absolute path there came back `DENIED / not granted
/// by any rule` — the verdict inverted, for the project root itself. A
/// `~` rule with no `home` to resolve against is left out.
///
/// `path` must be absolute; `..` and `.` in it are resolved lexically.
pub fn why_resolved(
    compiled: &CompiledPolicy,
    path: &std::path::Path,
    project_root: &std::path::Path,
    home: Option<&std::path::Path>,
    op: Op,
) -> Explanation {
    let resolve = |rules: &[AnnotatedValue]| -> Vec<AnnotatedValue> {
        rules
            .iter()
            .filter_map(|r| {
                let value = if r.value == "~" {
                    home?.to_path_buf()
                } else if let Some(rest) = r.value.strip_prefix("~/") {
                    home?.join(rest)
                } else {
                    project_root.join(&r.value)
                };
                Some(AnnotatedValue {
                    value: lexical(&value).to_string_lossy().into_owned(),
                    origin: r.origin.clone(),
                })
            })
            .collect()
    };
    let resolved = CompiledPolicy {
        filesystem_allow: resolve(&compiled.filesystem_allow),
        filesystem_read: resolve(&compiled.filesystem_read),
        filesystem_deny: resolve(&compiled.filesystem_deny),
        filesystem_write_deny: resolve(&compiled.filesystem_write_deny),
        filesystem_write_except: resolve(&compiled.filesystem_write_except),
        filesystem_mask: resolve(&compiled.filesystem_mask),
        filesystem_readonly_protect: resolve(&compiled.filesystem_readonly_protect),
        ..compiled.clone()
    };
    why_path(&resolved, &lexical(path).to_string_lossy(), op)
}

/// `path` with `.` dropped and `..` applied, without touching the
/// filesystem: a path hidden from the sandbox cannot be canonicalized.
fn lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn matching<'a>(rules: &'a [AnnotatedValue], path: &str) -> Option<&'a AnnotatedValue> {
    let mut best: Option<(&'a AnnotatedValue, usize)> = None;
    for r in rules {
        if !is_within(path, &r.value) {
            continue;
        }
        let depth = std::path::Path::new(&r.value).components().count();
        if best.is_none_or(|(_, best_depth)| depth > best_depth) {
            best = Some((r, depth));
        }
    }
    best.map(|(r, _)| r)
}

/// `why --host` in both contexts (`sandbox-provisioning`): the runtime's
/// answer and the provisioning process's, which share the filesystem but
/// not the network. Provisioning inherits nothing from `[network] allow`
/// and has only `[provisioning.network] allow`, so a host can be allowed in
/// one and refused in the other, and either answer alone misleads whoever
/// is asking about the other context. Returns `(runtime, provisioning)`.
pub fn why_host_in_contexts(
    compiled: &CompiledPolicy,
    provisioning_allow: &[String],
    host: &str,
) -> (Explanation, Explanation) {
    let mut during = why_host(&compiled.for_provisioning(provisioning_allow), host);
    // Refused there by devcroft's own default, whatever `[network] default`
    // says: provisioning has no network but its own allowlist. Attributed
    // to the manifest's `network.default`, it read as though the runtime
    // setting decided it.
    if !during.allowed {
        during = Explanation {
            allowed: false,
            origin: Some(Origin::Baseline),
            detail: format!(
                "denied by rule baseline: provisioning has no network but \
                 [provisioning.network] allow ({host} is not in it)"
            ),
        };
    }
    (why_host(compiled, host), during)
}

#[cfg(test)]
mod tests {

    /// The inversion this exists for: the project root, named absolutely,
    /// is the default grant — not `not granted by any rule`.
    #[test]
    fn an_absolute_path_is_judged_against_resolved_rules() {
        use std::path::Path;
        let (manifest, _) = crate::config::parse("[sandbox]\nname = \"w\"\n").unwrap();
        let compiled =
            crate::policy::compile(&manifest).with_provider_grants("nix", &["~/.cargo".into()]);
        let (root, home) = (Path::new("/work/p"), Some(Path::new("/home/u")));
        let at = |p: &str, op| why_resolved(&compiled, Path::new(p), root, home, op);

        assert!(at("/work/p/src/x.rs", Op::Write).allowed);
        assert_eq!(
            at("/work/p/src/x.rs", Op::Write).origin,
            Some(Origin::Workspace)
        );
        assert!(
            !at("/work/p/../q/x", Op::Read).allowed,
            "`..` leaves the root"
        );
        assert!(at("/home/u/.cargo/registry", Op::Read).allowed);
        assert!(!at("/home/u/.cargo/registry", Op::Write).allowed);
        let ssh = at("/home/u/.ssh/id_ed25519", Op::Read);
        assert_eq!(ssh.origin, Some(Origin::Baseline), "{}", ssh.detail);
        assert!(!at("/etc/shadow", Op::Read).allowed);
        // Without a home, a `~` rule cannot match anything.
        let no_home = why_resolved(
            &compiled,
            Path::new("/home/u/.cargo/registry"),
            root,
            None,
            Op::Read,
        );
        assert!(!no_home.allowed);
    }

    #[test]
    fn a_host_is_answered_in_both_contexts_each_with_its_own_rule() {
        let (manifest, _) =
            crate::config::parse("[sandbox]\nname = \"w\"\n\n[network]\ndefault = \"allow\"\n")
                .unwrap();
        let compiled = crate::policy::compile(&manifest);
        let allow = vec!["registry.example".to_string()];
        // Runtime allows everything; provisioning still only its own list.
        let (runtime, during) = why_host_in_contexts(&compiled, &allow, "elsewhere.example");
        assert!(runtime.allowed);
        assert!(!during.allowed);
        assert_eq!(during.origin, Some(Origin::Baseline), "{}", during.detail);
        let (_, during) = why_host_in_contexts(&compiled, &allow, "registry.example");
        assert!(during.allowed);
        assert_eq!(
            during.origin,
            Some(Origin::Manifest("provisioning.network.allow"))
        );
    }

    use super::super::compile;
    use super::*;
    use crate::config::parse;

    fn minimal_manifest() -> crate::config::Manifest {
        parse("[sandbox]\nname = \"myproj\"\n").unwrap().0
    }

    #[test]
    fn why_path_denies_credential_dir_as_baseline() {
        let compiled = compile(&minimal_manifest());
        let explanation = why_path(&compiled, "~/.aws/credentials", Op::Read);

        assert!(!explanation.allowed);
        assert_eq!(explanation.origin, Some(Origin::Baseline));
    }

    #[test]
    fn why_path_ungranted_path_has_no_origin() {
        let compiled = compile(&minimal_manifest());
        let explanation = why_path(&compiled, "~/.bashrc", Op::Read);

        assert!(!explanation.allowed);
        assert_eq!(explanation.origin, None);
        assert_eq!(explanation.detail, "denied: not granted by any rule");
    }

    #[test]
    fn why_path_ungranted_host_binary_has_no_origin() {
        let compiled = compile(&minimal_manifest());
        let explanation = why_path(&compiled, "/usr/bin/gcc", Op::Read);

        assert!(!explanation.allowed);
        assert_eq!(explanation.origin, None);
        assert_eq!(explanation.detail, "denied: not granted by any rule");
    }

    #[test]
    fn why_host_attributes_brew_network() {
        let mut manifest = minimal_manifest();
        manifest.network.allow = vec!["ghcr.io".into(), "github.com".into()];
        let hosts: Vec<String> = crate::brew_prefix::HOSTS
            .iter()
            .map(|h| h.to_string())
            .collect();

        // brew only.
        let brew_only = compile(&minimal_manifest()).with_brew_hosts(&hosts);
        let e = why_host(&brew_only, "formulae.brew.sh");
        assert!(e.allowed, "{}", e.detail);
        assert_eq!(e.origin, Some(Origin::BrewNetwork));
        let other = why_host(&brew_only, "example.com");
        assert!(!other.allowed, "{}", other.detail);

        // brew and the manifest: both named.
        let both = compile(&manifest).with_brew_hosts(&hosts);
        let e = why_host(&both, "ghcr.io");
        assert!(e.allowed);
        assert!(e.detail.contains("manifest:network.allow"), "{}", e.detail);
        assert!(e.detail.contains("brew:network"), "{}", e.detail);

        // Opted out: no brew hosts were passed, and none appear.
        let opted_out = compile(&minimal_manifest());
        assert!(
            !opted_out
                .network_allow_domain
                .iter()
                .any(|d| d.origin == Origin::BrewNetwork)
        );
        assert!(!why_host(&opted_out, "ghcr.io").allowed);
    }

    /// `add-session-locale` D4: on macOS every sandbox reads the locale
    /// tables, read-only, with their own origin, and nothing beside them.
    #[test]
    fn the_locale_tables_are_read_only_with_their_own_origin_on_macos() {
        let compiled = compile(&minimal_manifest()).with_brew_prefix("/opt/zb/abcd");
        let path = "/usr/share/locale/C.UTF-8/LC_CTYPE";
        let read = why_path(&compiled, path, Op::Read);
        let write = why_path(&compiled, path, Op::Write);
        let sibling = why_path(&compiled, "/usr/share/i18n", Op::Read);
        if cfg!(target_os = "macos") {
            assert!(read.allowed, "{}", read.detail);
            assert_eq!(read.origin, Some(Origin::EnvLocale));
            assert_eq!(
                compiled
                    .filesystem_read
                    .iter()
                    .filter(|r| r.value == "/usr/share/locale")
                    .count(),
                1
            );
        } else {
            assert_ne!(read.origin, Some(Origin::EnvLocale));
        }
        assert!(!write.allowed, "{}", write.detail);
        assert_ne!(sibling.origin, Some(Origin::EnvLocale));
        assert_eq!(
            serde_json::from_str::<Origin>("\"env:locale\"").ok(),
            Some(Origin::EnvLocale)
        );
    }

    #[test]
    fn why_path_attributes_brew_prefix_and_nothing_beside_it() {
        let compiled = compile(&minimal_manifest()).with_brew_prefix("/opt/zb/abcd");

        let inside = why_path(&compiled, "/opt/zb/abcd/bin/jq", Op::Write);
        assert!(inside.allowed, "{}", inside.detail);
        assert_eq!(inside.origin, Some(Origin::BrewPrefix));

        // Another sandbox's prefix, and the parent directory, are not granted.
        for path in ["/opt/zb/wxyz/bin/jq", "/opt/zb"] {
            let other = why_path(&compiled, path, Op::Read);
            assert!(!other.allowed, "{path}: {}", other.detail);
            assert_eq!(other.origin, None, "{path}");
        }
    }

    #[test]
    fn why_path_allows_workspace_dir_with_workspace_origin() {
        let compiled = compile(&minimal_manifest());
        let explanation = why_path(&compiled, "src/main.rs", Op::Write);

        assert!(explanation.allowed);
        assert_eq!(explanation.origin, Some(Origin::Workspace));
    }

    #[test]
    fn why_path_write_is_denied_for_provider_read_only_grant() {
        let compiled =
            compile(&minimal_manifest()).with_provider_grants("nix", &["/nix/store".into()]);
        let explanation = why_path(&compiled, "/nix/store/abc/bin/tool", Op::Write);

        assert!(!explanation.allowed);
        assert_eq!(explanation.origin, None);
    }

    #[test]
    fn why_host_allowed_when_default_allow() {
        let (manifest, _) =
            parse("[sandbox]\nname = \"myproj\"\n[network]\ndefault = \"allow\"\n").unwrap();
        let explanation = why_host(&compile(&manifest), "example.com");
        assert!(explanation.allowed);
        assert_eq!(
            explanation.origin,
            Some(Origin::Manifest("network.default"))
        );
    }

    #[test]
    fn why_host_allowed_when_in_allowlist() {
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            allow = ["github.com"]
            "#,
        )
        .unwrap();
        let explanation = why_host(&compile(&manifest), "github.com");
        assert!(explanation.allowed);
        assert_eq!(explanation.origin, Some(Origin::Manifest("network.allow")));
    }

    #[test]
    fn why_host_denied_when_not_in_allowlist() {
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            allow = ["github.com"]
            "#,
        )
        .unwrap();
        let explanation = why_host(&compile(&manifest), "evil.example");
        assert!(!explanation.allowed);
        assert_eq!(
            explanation.origin,
            Some(Origin::Manifest("network.default"))
        );
    }
}
