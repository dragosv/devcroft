//! `devcroft policy --render`: a human-readable dump of the compiled
//! policy with every rule's origin shown alongside it.

use super::{AnnotatedValue, CompiledPolicy};
use std::fmt::Write;

/// Render `compiled` for `policy --render`. Deterministic: same input,
/// same output, since it walks [`CompiledPolicy`]'s already-ordered lists.
pub fn render(compiled: &CompiledPolicy) -> String {
    let mut out = String::new();
    writeln!(out, "sandbox: {}", compiled.sandbox_name).unwrap();
    writeln!(out).unwrap();
    render_section(&mut out, "filesystem.allow", &compiled.filesystem_allow);
    render_section(&mut out, "filesystem.read", &compiled.filesystem_read);
    render_section(&mut out, "filesystem.deny", &compiled.filesystem_deny);
    // A path's own metadata, so a path through it resolves; never what lies
    // beneath it (`fix-macos-agent-baseline` D3). Rendered on both platforms, as
    // `unix_socket.bind` is, so an empty one on Linux says so rather than
    // leaving a reader to wonder.
    render_section(
        &mut out,
        "filesystem.metadata",
        &compiled.filesystem_metadata,
    );
    if cfg!(target_os = "macos") {
        let parent = crate::runtime::local_temp::parent();
        write!(
            out,
            "filesystem.private_temp: {} (baseline)",
            parent.display()
        )
        .unwrap();
        if let Some(own) = &compiled.local_temp {
            write!(out, ", except {own}").unwrap();
        }
        writeln!(out).unwrap();
    }
    // Only once an `up` recorded one; each wins over `filesystem.allow`.
    if !compiled.filesystem_write_deny.is_empty() {
        render_section(
            &mut out,
            "filesystem.write_deny",
            &compiled.filesystem_write_deny,
        );
        render_section(
            &mut out,
            "filesystem.write_deny, except",
            &compiled.filesystem_write_except,
        );
    }
    if !compiled.filesystem_mask.is_empty() {
        render_section(&mut out, "filesystem.mask", &compiled.filesystem_mask);
    }
    if !compiled.filesystem_readonly_protect.is_empty() {
        render_section(
            &mut out,
            "filesystem.readonly_protect",
            &compiled.filesystem_readonly_protect,
        );
    }
    writeln!(out).unwrap();
    writeln!(out, "network.block: {}", compiled.network_block).unwrap();
    render_section(
        &mut out,
        "network.allow_domain",
        &compiled.network_allow_domain,
    );
    // Rendered even though it is a different value type, for the reason
    // the whole command exists: nothing may reach the backend that
    // `--render` cannot show. An `open_port` in `profile.json` that the
    // rendered policy omitted would be exactly the invisible rule this
    // invariant forbids.
    writeln!(out, "network.ports:").unwrap();
    if compiled.network_ports.is_empty() {
        writeln!(out, "  (none)").unwrap();
    } else {
        for p in &compiled.network_ports {
            writeln!(out, "  {:<40} {}", p.value, p.origin).unwrap();
        }
    }
    // Only when set, so a manifest without the key renders as it did
    // before the key existed. When set, it is the rule that matters: under
    // it the `network.ports` list above grants nothing extra, and the
    // compiled profile carries no TCP port rule at all, so this line is the
    // only place a reader learns why (`allow-loopback-ephemeral-ports` L4).
    if compiled.network_loopback_any {
        writeln!(
            out,
            "network.loopback: {:<30} manifest:network.loopback",
            "any port, own namespace only"
        )
        .unwrap();
    }
    // Where every port in this policy actually lives — its own line
    // rather than a footnote under `network.ports`, because network
    // isolation is a property of the *sandbox*, not of the ports.
    //
    // The first version of this annotated the ports section instead,
    // which silently omitted the case that matters most: a manifest
    // declaring services and no ports still gets its own namespace (the
    // services bind ports of their own, from the provider's
    // declarations), and with nothing in `network.ports` to annotate,
    // the rendered policy said nothing at all about it.
    //
    // Two sandboxes whose rendered policy is byte-identical must not
    // behave differently, and "can the host reach this" is the first
    // difference a user meets. Stated as a condition where it is one:
    // `--render` reads the manifest alone, so it cannot know whether the
    // provider declares services, and cannot know whether this host
    // supports namespaces at all — only a real `up` probes that, and
    // warns there when it does not.
    writeln!(out, "network.namespace: {}", namespace_summary(compiled)).unwrap();
    // Only when something is requested, so a manifest without allocation
    // renders exactly as it did before allocation existed. A request is
    // never omitted, and a port is never invented: without a recorded one
    // it is pending, since only `up` chooses it and only where the sandbox
    // shares the host's loopback.
    if !compiled.allocations.is_empty() {
        writeln!(out, "network.allocations:").unwrap();
        for (service, var, port) in &compiled.allocations {
            let name = format!("{service}.{var}");
            match port {
                Some(port) => writeln!(out, "  {name:<40} {port} (allocated)").unwrap(),
                None => writeln!(
                    out,
                    "  {name:<40} pending: chosen at `up` where this sandbox shares the \
                     host's loopback"
                )
                .unwrap(),
            }
        }
    }
    // `network_proxy_port` is `None` until an actual `up` starts the
    // proxy and folds it in (`CompiledPolicy::with_proxy_port`'s doc) —
    // a fresh `policy --render` against the manifest alone can only ever
    // show whether filtering is *requested*, matching the same
    // provider-grants-are-live-only caveat this command already carries.
    match compiled.network_proxy_port {
        Some(port) => writeln!(out, "network.proxy: 127.0.0.1:{port} (running)").unwrap(),
        None if compiled.wants_egress_proxy() => {
            writeln!(out, "network.proxy: requested, not yet started (run `up`)").unwrap()
        }
        None => writeln!(out, "network.proxy: not requested").unwrap(),
    }
    // Only when there are any, so a sandbox without brokers renders as it
    // did before brokering existed. Each host is reachable only through its
    // endpoint: `nono-proxy` refuses a plain `CONNECT` to a route's host.
    if !compiled.credentials_broker.is_empty() {
        render_section(&mut out, "credentials.broker", &compiled.credentials_broker);
    }
    if !compiled.agent_launch_env.is_empty() {
        render_section(&mut out, "agent.launch_env", &compiled.agent_launch_env);
    }
    if !compiled.not_applied.is_empty() {
        writeln!(out, "not_applied:").unwrap();
        for na in &compiled.not_applied {
            writeln!(
                out,
                "  {:<40} {} (not applied: untrusted — {})",
                na.key, na.origin, na.summary
            )
            .unwrap();
        }
    }
    // Rendered unconditionally, on both platforms, because the policy
    // invariant is that nothing reaches the backend that `--render` cannot
    // show — and the Linux/macOS split here is about which platform *acts*
    // on the entry, not about which one compiles it.
    render_section(&mut out, "unix_socket.bind", &compiled.unix_socket_bind);
    // Stated as a rule over the sections above rather than as a third
    // list of the same paths — the same reasoning as the filesystem view
    // note below. On Linux it is Landlock's own semantics (a read grant
    // carries execute; nothing else does); on macOS it is rules devcroft
    // appends to the library's profile (`capability_set::
    // scope_exec_to_read_grants`), derived from exactly the grants
    // Seatbelt received. Same statement on both platforms, because the
    // sandbox behaves the same on both — which it did not until those
    // rules existed (docs/known-gaps.md, "Host binaries execute on
    // macOS").
    writeln!(
        out,
        "process.exec: filesystem.allow + filesystem.read only               baseline"
    )
    .unwrap();
    writeln!(out).unwrap();
    render_filesystem_view_note(&mut out);
    if let Some(id) = &compiled.sandbox_identity {
        writeln!(out, "identity: {id}").unwrap();
    }
    // Only once an `up` recorded it: the manifest alone cannot say where a
    // name resolves, and inventing an answer is what this command forbids.
    if let Some(record) = &compiled.base_runtime {
        render_base_runtime(&mut out, record, "resolve", None);
    }
    out
}

/// `add-runtime-provenance`: one line per base name and lookup form, then
/// the totals. Reporting only; it adds no access.
/// `resolve` and `shell` are a VM guest's: where it resolves, and its shell.
pub(crate) fn render_base_runtime(
    out: &mut String,
    record: &crate::runtime::provenance::Record,
    resolve: &str,
    shell: Option<&str>,
) {
    writeln!(out).unwrap();
    writeln!(
        out,
        "base.runtime (revision {}; where shell and userland {resolve}):",
        record.revision
    )
    .unwrap();
    if let Some(shell) = shell {
        writeln!(out, "  shell: {shell}").unwrap();
    }
    // `add-own-userland` D5: the `native:` entries below are deliberate, and
    // the reason is stated where they are listed.
    if let Some(reason) = &record.native {
        writeln!(out, "  native mode: {reason}").unwrap();
    }
    for e in &record.entries {
        let lookup = if e.lookup == crate::runtime::provenance::BY_NAME {
            format!("{} (by name)", e.name)
        } else {
            e.lookup.clone()
        };
        writeln!(out, "  {lookup:<24} {}", e.provenance).unwrap();
    }
    let counts = record
        .counts()
        .iter()
        .map(|(k, n)| format!("{k} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    writeln!(out, "  totals: {counts}").unwrap();
}

/// `add-mount-isolation` spec: "`policy --render` SHALL show what a
/// sandbox's view contains, with the same origin attribution every other
/// compiled rule carries."
///
/// **Not a second rendering of the same paths — a note explaining that
/// the sections already above are that rendering.** `fleet::mount::
/// construct_view`'s grants come from `CapabilityPlan::resolved_grants`,
/// which reads exactly `filesystem_allow` and `filesystem_read` — the
/// same two lists `filesystem.allow`/`filesystem.read` above already
/// render, origins included (`policy/capability_set.rs`'s own doc: the
/// two are computed by one shared resolver specifically so they cannot
/// diverge). A second, separate "filesystem.view" section repeating the
/// identical entries would violate the render module's own determinism
/// property in spirit even if not in fact — two sections that must
/// always agree are one invariant away from silently not agreeing.
///
/// **`/proc` is named as an unbounded exposure, not folded into "exactly
/// the granted paths" — found by adversarial review, and correctly.** An
/// earlier version of this note said the view contains "exactly" the
/// granted paths "plus... the keeper's own /proc", which reads as a
/// small, scoped addition. It is not: `fleet::mount::mount_proc` binds
/// the host's *entire* procfs, so a sandbox can enumerate and read
/// `/proc/<pid>` for every process on the host, sandboxed or not (subject
/// to ordinary DAC — this is visibility, not access). That is
/// deliberate and load-bearing (`mount_proc`'s own doc: a fresh instance
/// would need PID-namespace ownership this change doesn't take), but a
/// reader of `policy --render` — the one command that exists specifically
/// so nothing reaches the backend unshown — deserves to be told the real
/// shape, not a phrase that reads as bounded when it is not.
///
/// What else is not in either list above, named here instead of being
/// left for a reader to discover by surprise: the view also always
/// contains a private `/tmp` (when `/tmp` is granted — never a bind of
/// the host's shared one), a minimal `/dev`, and the standard
/// merged-`/usr` compatibility symlinks (`/lib`, `/lib64`, `/bin`,
/// `/sbin`) where this host has them. None of these has a
/// manifest/provider/baseline origin to attribute, because none is a
/// policy *rule* — they are the keeper's own unconditional construction
/// requirements, the same category `KEEPER_SYSTEM_READ`'s entries above
/// are, just not expressed as compiled grants.
fn render_filesystem_view_note(out: &mut String) {
    // No mount namespace, no view — and saying otherwise would misdescribe
    // the boundary on the one command that exists so nothing reaches the
    // backend unshown. The unix-socket half is called out explicitly
    // because it is the part a reader would otherwise assume is lost with
    // the view: it is not, it just moves to the network axis
    // (add-macos-unix-socket-scoping, measured — see
    // tests/unix_socket_not_mediated.rs).
    if !cfg!(target_os = "linux") {
        writeln!(
            out,
            "filesystem.view: none — mount namespaces are Linux-only, so this platform \
             builds no filesystem view and nothing narrows what the sandbox can see \
             beyond the rules above. Reachability of unix sockets is unaffected by \
             that: under `network.default = \"deny\"` this platform's sandbox denies \
             connect() to any pathname unix socket it was not granted, on the network \
             axis instead (see `devcroft doctor`'s pathname-unix-sockets capability)"
        )
        .unwrap();
        return;
    }
    writeln!(
        out,
        "filesystem.view: every sandbox's mount view (add-mount-isolation) contains the \
         paths listed under filesystem.allow/filesystem.read above, bind-mounted \
         read-write/read-only to match, plus a private /tmp (when granted), a minimal /dev, \
         and merged-/usr compatibility symlinks — none of which has a rule origin, since none \
         is granted by the manifest or a provider. It ALSO contains the host's entire /proc \
         (bind-mounted, not a fresh instance): every process on this host is visible and \
         enumerable from inside the sandbox, not only the sandbox's own — a known, deliberate \
         gap (no PID namespace is taken; see docs/known-gaps.md), not a bounded keeper need"
    )
    .unwrap();
}

/// How [`render`] describes where this sandbox's ports live.
///
/// Mirrors `CompiledPolicy::wants_network_isolation` exactly, including
/// its two-part condition — a sandbox is isolated when egress is denied
/// *and* there is something to isolate, which is either a declared port
/// or a provider-declared service. Only the first of those is visible in
/// a manifest, hence the conditional wording in the middle arm.
fn namespace_summary(compiled: &CompiledPolicy) -> &'static str {
    // Namespaces are a Linux primitive; `fleet::netns` has no macOS
    // equivalent and `up` degrades there. Rendering "own" off Linux
    // described an isolation the sandbox will not get — and, worse,
    // attributed the UDP denial to it, which is then also untrue.
    if !cfg!(target_os = "linux") {
        return "shared with the host (network namespaces are Linux-only; \
                this platform has no equivalent)";
    }
    if !compiled.network_block {
        // `default = "allow"` never isolates: an isolated namespace has
        // no route to the real network, and with no proxy there is
        // nothing to relay through.
        "shared with the host (network.default = \"allow\")"
    } else if !compiled.network_ports.is_empty() {
        "own (declared ports are reachable inside the sandbox and via \
         `ssh -L <local>:127.0.0.1:<port> <name>.devcroft`, not on the host's loopback)"
    } else {
        // No longer conditional on services: every `network.default =
        // \"deny\"` sandbox is isolated, because Landlock's network rules
        // are TCP-only and the namespace is what denies UDP.
        "own (denies UDP, which Landlock's TCP-only network rules do not)"
    }
}

/// The provisioning context (`sandbox-provisioning` P2): the policy a
/// provider's activation script runs under, in its own process. Rendered
/// as its network alone, since that is all that differs from the runtime
/// policy above, and rendered even when empty: the spec has the effective
/// provisioning policy shown, not implied, and "none" is the case where
/// a reader would otherwise assume the runtime's allowlist applies.
pub fn render_provisioning(
    provisioning: &CompiledPolicy,
    provider: Option<crate::provider::ProviderKind>,
) -> String {
    let mut out = String::new();
    writeln!(out).unwrap();
    writeln!(
        out,
        "provisioning: (the provider's activation script, in its own process; \
         the filesystem above, and only this network, nothing inherited)"
    )
    .unwrap();
    render_section(
        &mut out,
        "provisioning.network.allow_domain",
        &provisioning.network_allow_domain,
    );
    // The policy spec's "Package-manager authority renders separately from
    // filesystem grants": its own entry, never a write grant on the store.
    writeln!(
        out,
        "provisioning.package_manager: none — the activation script is project code, and \
         neither it nor a session holds the Nix daemon or a writable store; `up` refuses \
         a grant that would give either    baseline"
    )
    .unwrap();
    if let Some(provider) = provider {
        let reach = provider.resolution_reach();
        let name = provider.static_name();
        if reach.confined {
            writeln!(
                out,
                "resolution: at `up`, confined by the materialization policy below, not by \
                 this one    provider:{name}"
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "resolution: host-side at `up`, before any boundary exists, so not confined by \
                 this policy    provider:{name}"
            )
            .unwrap();
        }
        writeln!(out, "  runs:       {}", reach.runs).unwrap();
        writeln!(out, "  evaluates:  {}", reach.evaluates).unwrap();
        writeln!(
            out,
            "  authority:  {}",
            reach.authority.unwrap_or("no package manager")
        )
        .unwrap();
    }
    out
}

/// The materialization context of `policy --render`
/// (`add-confined-materialization` 1.6): `policy` is the one an artifact
/// provider's installer ran under, as recorded with its object. Every field
/// [`CompiledPolicy::to_capability_plan`] hands the backend is listed here,
/// with its origin, since the installer's process applies nothing else.
pub fn render_materialization(policy: &CompiledPolicy, provider: &str) -> String {
    let mut out = String::new();
    writeln!(out).unwrap();
    writeln!(
        out,
        "materialization: ({provider}'s installer, at `up` in its own process, building this \
         sandbox's object; only this filesystem and network, nothing from the runtime or \
         provisioning policy above)"
    )
    .unwrap();
    let sections: [(&str, &[AnnotatedValue]); 3] = [
        ("materialization.filesystem.allow", &policy.filesystem_allow),
        ("materialization.filesystem.read", &policy.filesystem_read),
        ("materialization.filesystem.deny", &policy.filesystem_deny),
    ];
    for (title, values) in sections {
        render_section(&mut out, title, values);
    }
    if !policy.filesystem_metadata.is_empty() {
        render_section(
            &mut out,
            "materialization.filesystem.metadata",
            &policy.filesystem_metadata,
        );
    }
    if let Some(own) = &policy.local_temp {
        writeln!(out, "materialization.filesystem.private_temp: except {own}").unwrap();
    }
    if !policy.filesystem_write_deny.is_empty() {
        render_section(
            &mut out,
            "materialization.filesystem.write_deny",
            &policy.filesystem_write_deny,
        );
        render_section(
            &mut out,
            "materialization.filesystem.write_deny, except",
            &policy.filesystem_write_except,
        );
    }
    writeln!(
        out,
        "materialization.network.block: {}",
        policy.network_block
    )
    .unwrap();
    render_section(
        &mut out,
        "materialization.network.allow_domain",
        &policy.network_allow_domain,
    );
    if !policy.network_ports.is_empty() {
        writeln!(out, "materialization.network.ports:").unwrap();
        for p in &policy.network_ports {
            writeln!(out, "  {:<40} {}", p.value, p.origin).unwrap();
        }
    }
    if policy.network_loopback_any {
        writeln!(out, "materialization.network.loopback: any port").unwrap();
    }
    match policy.network_proxy_port {
        Some(port) => writeln!(
            out,
            "materialization.network.proxy: 127.0.0.1:{port} (while the installer ran)"
        )
        .unwrap(),
        None => writeln!(
            out,
            "materialization.network.proxy: none (no host to reach, so no network)"
        )
        .unwrap(),
    }
    if !policy.credentials_broker.is_empty() {
        render_section(
            &mut out,
            "materialization.credentials.broker",
            &policy.credentials_broker,
        );
    }
    if !policy.unix_socket_bind.is_empty() {
        render_section(
            &mut out,
            "materialization.unix_socket.bind",
            &policy.unix_socket_bind,
        );
    }
    // macOS: the keychain services re-allowed over the library's own
    // denial, and those the installer can't look up (C2).
    if !policy.mach_lookup_allow.is_empty() {
        render_section(
            &mut out,
            "materialization.mach_lookup.allow",
            &policy.mach_lookup_allow,
        );
    }
    if !policy.mach_lookup_deny.is_empty() {
        render_section(
            &mut out,
            "materialization.mach_lookup.deny",
            &policy.mach_lookup_deny,
        );
    }
    writeln!(out, "materialization.signal_mode: {}", policy.signal_mode).unwrap();
    writeln!(
        out,
        "materialization.process.exec: materialization.filesystem.allow + \
         materialization.filesystem.read only    baseline"
    )
    .unwrap();
    out
}

fn render_section(out: &mut String, title: &str, values: &[AnnotatedValue]) {
    writeln!(out, "{title}:").unwrap();
    if values.is_empty() {
        writeln!(out, "  (none)").unwrap();
        return;
    }
    for v in values {
        if v.origin.is_executable() {
            writeln!(out, "  {:<40} {}", v.value, v.origin).unwrap();
        } else {
            writeln!(out, "  {:<40} {} (no-exec)", v.value, v.origin).unwrap();
        }
    }
}

fn is_manifest_compile_origin(origin: &super::Origin) -> bool {
    matches!(
        origin,
        super::Origin::Workspace | super::Origin::Manifest(_) | super::Origin::Baseline
    )
}

/// Compares a verified recorded generation's runtime policy against the
/// current manifest's desired runtime policy (`add-ux-diagnostics-phase2` D4).
///
/// Explicitly labels both views, separates `up`-resolved provider/runtime
/// grants from manifest-owned differences, and compares provisioning
/// allowlists in their own labeled section rather than mixing runtime and
/// provisioning policies.
pub fn diff_labeled(recorded: &CompiledPolicy, desired: &CompiledPolicy) -> String {
    let mut out = String::new();
    writeln!(out, "--- recorded (generation runtime policy)").unwrap();
    writeln!(
        out,
        "+++ desired (current manifest runtime policy after read-only admission)"
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "runtime (manifest and baseline rules):").unwrap();

    let mut any_runtime_diff = false;

    if recorded.network_block != desired.network_block {
        any_runtime_diff = true;
        writeln!(out, "- network.block: {}", recorded.network_block).unwrap();
        writeln!(out, "+ network.block: {}", desired.network_block).unwrap();
    }
    if recorded.network_loopback_any != desired.network_loopback_any {
        any_runtime_diff = true;
        writeln!(
            out,
            "- network.loopback: {}",
            if recorded.network_loopback_any {
                "any"
            } else {
                "declared"
            }
        )
        .unwrap();
        writeln!(
            out,
            "+ network.loopback: {}",
            if desired.network_loopback_any {
                "any"
            } else {
                "declared"
            }
        )
        .unwrap();
    }

    let mut diff_str_section = |label: &str, rec: &[AnnotatedValue], des: &[AnnotatedValue]| {
        let rec_m: Vec<(String, String)> = rec
            .iter()
            .filter(|a| is_manifest_compile_origin(&a.origin))
            .map(|a| (a.value.clone(), a.origin.to_string()))
            .collect();
        let des_m: Vec<(String, String)> = des
            .iter()
            .filter(|a| is_manifest_compile_origin(&a.origin))
            .map(|a| (a.value.clone(), a.origin.to_string()))
            .collect();
        for item in &rec_m {
            if !des_m.contains(item) {
                any_runtime_diff = true;
                writeln!(out, "- {label}: {} ({})", item.0, item.1).unwrap();
            }
        }
        for item in &des_m {
            if !rec_m.contains(item) {
                any_runtime_diff = true;
                writeln!(out, "+ {label}: {} ({})", item.0, item.1).unwrap();
            }
        }
    };

    diff_str_section(
        "filesystem.allow",
        &recorded.filesystem_allow,
        &desired.filesystem_allow,
    );
    diff_str_section(
        "filesystem.read",
        &recorded.filesystem_read,
        &desired.filesystem_read,
    );
    diff_str_section(
        "filesystem.deny",
        &recorded.filesystem_deny,
        &desired.filesystem_deny,
    );
    diff_str_section(
        "filesystem.metadata",
        &recorded.filesystem_metadata,
        &desired.filesystem_metadata,
    );
    diff_str_section(
        "network.allow_domain",
        &recorded.network_allow_domain,
        &desired.network_allow_domain,
    );

    let rec_ports: Vec<(u16, String)> = recorded
        .network_ports
        .iter()
        .filter(|a| is_manifest_compile_origin(&a.origin))
        .map(|a| (a.value, a.origin.to_string()))
        .collect();
    let des_ports: Vec<(u16, String)> = desired
        .network_ports
        .iter()
        .filter(|a| is_manifest_compile_origin(&a.origin))
        .map(|a| (a.value, a.origin.to_string()))
        .collect();
    for item in &rec_ports {
        if !des_ports.contains(item) {
            any_runtime_diff = true;
            writeln!(out, "- network.ports: {} ({})", item.0, item.1).unwrap();
        }
    }
    for item in &des_ports {
        if !rec_ports.contains(item) {
            any_runtime_diff = true;
            writeln!(out, "+ network.ports: {} ({})", item.0, item.1).unwrap();
        }
    }

    let rec_na: Vec<(String, String)> = recorded
        .not_applied
        .iter()
        .map(|na| (na.key.clone(), na.summary.clone()))
        .collect();
    let des_na: Vec<(String, String)> = desired
        .not_applied
        .iter()
        .map(|na| (na.key.clone(), na.summary.clone()))
        .collect();
    for item in &rec_na {
        if !des_na.contains(item) {
            any_runtime_diff = true;
            writeln!(out, "- not_applied: {} ({})", item.0, item.1).unwrap();
        }
    }
    for item in &des_na {
        if !rec_na.contains(item) {
            any_runtime_diff = true;
            writeln!(out, "+ not_applied: {} ({})", item.0, item.1).unwrap();
        }
    }

    if !any_runtime_diff {
        writeln!(out, "  (no runtime manifest policy differences)").unwrap();
    }

    // Separate section for `up`-resolved grants present in `recorded` that
    // cannot be derived from the manifest alone.
    let mut up_grants: Vec<String> = Vec::new();
    for (label, list) in [
        ("filesystem.allow", &recorded.filesystem_allow),
        ("filesystem.read", &recorded.filesystem_read),
        ("filesystem.deny", &recorded.filesystem_deny),
        ("network.allow_domain", &recorded.network_allow_domain),
        ("credentials.broker", &recorded.credentials_broker),
    ] {
        for item in list {
            if !is_manifest_compile_origin(&item.origin) {
                up_grants.push(format!("{label}: {} ({})", item.value, item.origin));
            }
        }
    }
    for p in &recorded.network_ports {
        if !is_manifest_compile_origin(&p.origin) {
            up_grants.push(format!("network.ports: {} ({})", p.value, p.origin));
        }
    }
    writeln!(out).unwrap();
    writeln!(
        out,
        "recorded_only_up_grants (resolved at `up`, not computed from manifest alone):"
    )
    .unwrap();
    if up_grants.is_empty() {
        writeln!(out, "  (none)").unwrap();
    } else {
        for g in up_grants {
            writeln!(out, "  {g}").unwrap();
        }
    }

    // Provisioning allowlist compared in its own labeled section, never mixed
    // into runtime rules.
    writeln!(out).unwrap();
    writeln!(
        out,
        "provisioning (separate from runtime; [provisioning.network] allow):"
    )
    .unwrap();
    let mut any_prov_diff = false;
    for host in &recorded.provisioning_network_allow {
        if !desired.provisioning_network_allow.contains(host) {
            any_prov_diff = true;
            writeln!(out, "- {host}").unwrap();
        }
    }
    for host in &desired.provisioning_network_allow {
        if !recorded.provisioning_network_allow.contains(host) {
            any_prov_diff = true;
            writeln!(out, "+ {host}").unwrap();
        }
    }
    if !any_prov_diff {
        writeln!(out, "  (no provisioning allowlist differences)").unwrap();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::super::{Origin, compile};
    use super::*;
    use crate::config::parse;

    /// The policy spec's "Package-manager authority renders separately from
    /// filesystem grants", and task 29: every provider's resolution says what
    /// it runs and what authority it holds, apart from the filesystem, and
    /// the store is never a write grant.
    #[test]
    fn package_manager_authority_is_its_own_entry_per_provider() {
        use crate::provider::ProviderKind;
        let (manifest, _) = parse("[sandbox]\nname = \"p\"\n").unwrap();
        let compiled = compile(&manifest).with_provider_grants("nix", &["/nix/store".to_owned()]);
        for kind in [
            ProviderKind::Flox,
            ProviderKind::Nix,
            ProviderKind::Devbox,
            ProviderKind::Devenv,
            ProviderKind::Mise,
            ProviderKind::Pixi,
        ] {
            let out = render_provisioning(&compiled.for_provisioning(&[]), Some(kind));
            assert!(out.contains("provisioning.package_manager: none"), "{out}");
            assert!(
                out.contains(&format!("provider:{}", kind.static_name())),
                "{kind:?}: {out}"
            );
            let daemon = out.contains("authority:  the Nix daemon");
            let artifact_tier = matches!(kind, ProviderKind::Mise | ProviderKind::Pixi);
            assert_eq!(daemon, !artifact_tier, "{kind:?}: {out}");
        }
        let runtime = render(&compiled);
        let allow = runtime.split("filesystem.read:").next().unwrap();
        assert!(
            !allow.contains("/nix/store"),
            "never a write grant:\n{runtime}"
        );
    }

    /// The lines of one `name:` section, up to the next heading.
    fn section<'a>(out: &'a str, name: &str) -> Vec<&'a str> {
        let heading = format!("{name}:");
        out.lines()
            .skip_while(|l| *l != heading)
            .skip(1)
            .take_while(|l| l.starts_with("  "))
            .collect()
    }

    /// `fix-macos-agent-baseline`: the metadata-only rule has a section of
    /// its own, after `filesystem.deny`, on both platforms; on macOS it
    /// lists the `/etc` link with origin `baseline` and no other section
    /// lists `/etc` in either spelling. Neither platform's baseline renders
    /// the ICU data.
    #[test]
    fn metadata_rules_render_in_their_own_section() {
        let (manifest, _) = parse("[sandbox]\nname = \"m\"\n").unwrap();
        let out = render(&compile(&manifest));
        let deny = out.find("filesystem.deny:").unwrap();
        let metadata = out.find("filesystem.metadata:").expect("section rendered");
        assert!(deny < metadata, "{out}");
        let rules = section(&out, "filesystem.metadata");
        if cfg!(target_os = "macos") {
            assert_eq!(rules, [format!("  {:<40} baseline", "/etc")], "{out}");
            for other in ["filesystem.allow", "filesystem.read", "filesystem.deny"] {
                assert!(
                    !section(&out, other).iter().any(|l| l
                        .split_whitespace()
                        .next()
                        .is_some_and(|p| p.ends_with("/etc"))),
                    "{other}: {out}"
                );
            }
        } else {
            assert_eq!(rules, ["  (none)"], "{out}");
        }
        // The ICU data is named by whoever needs it, never by the baseline
        // (D1, withdrawn).
        assert!(!out.contains("/usr/share/icu"), "{out}");
    }

    /// An artifact written before the list existed reads back, as a policy
    /// with no metadata rule, and renders whole.
    #[test]
    fn an_artifact_without_the_metadata_list_reads_and_renders() {
        let (manifest, _) = parse("[sandbox]\nname = \"old\"\n").unwrap();
        let mut json = serde_json::to_value(compile(&manifest)).unwrap();
        json.as_object_mut().unwrap().remove("filesystem_metadata");
        let old: CompiledPolicy = serde_json::from_value(json).expect("old artifact reads");
        assert!(old.filesystem_metadata.is_empty());
        let out = render(&old);
        assert_eq!(section(&out, "filesystem.metadata"), ["  (none)"], "{out}");
        assert!(old.to_capability_plan().filesystem_metadata.is_empty());
    }

    #[test]
    fn render_shows_workspace_and_baseline_origins() {
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            default = "allow"
            allow = ["github.com"]
            "#,
        )
        .unwrap();
        let out = render(&compile(&manifest));

        assert!(out.contains("sandbox: myproj"));
        assert!(out.contains("workspace"), "{out}");
        assert!(!out.contains("manifest:filesystem"), "{out}");
        assert!(out.contains("~/.ssh") && out.contains("baseline"));
        assert!(out.contains("network.block: false"));
        assert!(out.contains("github.com") && out.contains("manifest:network.allow"));
    }

    #[test]
    fn render_marks_macos_sdk_grant_no_exec() {
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        let out = render(
            &compile(&manifest)
                .with_macos_sdk_grant("/Library/Developer/CommandLineTools/SDKs/MacOSX15.5.sdk"),
        );
        assert!(
            out.lines().any(|l| {
                l.contains("/Library/Developer/CommandLineTools/SDKs/MacOSX15.5.sdk")
                    && l.contains("host:macos-sdk (no-exec)")
            }),
            "{out}"
        );
    }

    /// `add-mount-isolation` spec: "policy --render SHALL show what a
    /// sandbox's view contains." Not a separate section (see
    /// `render_filesystem_view_note`'s own doc for why) — just confirms
    /// the note is actually there rather than a stale claim in a comment.
    ///
    /// Asserted per-platform, because off Linux the honest answer is that
    /// there is no view at all: claiming one would misdescribe the
    /// boundary on the one command that exists so nothing reaches the
    /// backend unshown. A single shared assertion here would have to be
    /// weak enough to pass against either message, which is precisely the
    /// vacuous-assertion trap `tests/unix_socket_not_mediated.rs`'s own
    /// platform split exists to avoid.
    #[test]
    fn render_explains_the_filesystem_view() {
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        let out = render(&compile(&manifest));
        assert!(out.contains("filesystem.view:"));
        if cfg!(target_os = "linux") {
            assert!(out.contains("filesystem.allow/filesystem.read"));
        } else {
            assert!(
                out.contains("none \u{2014} mount namespaces are Linux-only"),
                "off Linux the note must say there is no view, not describe one: {out}"
            );
            // The reachability half must survive the absence of a view,
            // and must say so here — a reader who sees "no filesystem
            // view" would otherwise reasonably assume the unix-socket
            // guarantee went with it.
            assert!(
                out.contains("pathname unix socket"),
                "the note must still state what does hold off Linux: {out}"
            );
        }
    }

    #[test]
    fn render_states_the_exec_rule_with_a_baseline_origin() {
        let (manifest, _) = parse("[sandbox]\nname = \"rendertest\"\n").unwrap();
        let out = render(&compile(&manifest));
        let line = out
            .lines()
            .find(|l| l.starts_with("process.exec:"))
            .expect("process.exec line");
        assert!(
            line.contains("filesystem.allow + filesystem.read only"),
            "{line}"
        );
        assert!(line.trim_end().ends_with("baseline"), "{line}");
    }

    /// `allow-loopback-ephemeral-ports` spec: "Rendering a sandbox that
    /// opted in", and its default: absent when the key is.
    #[test]
    fn render_shows_loopback_any_with_its_origin_and_scope_only_when_set() {
        let (m, _) =
            parse("[sandbox]\nname = \"lb\"\n[network]\ndefault = \"deny\"\nloopback = \"any\"\n")
                .unwrap();
        let out = render(&compile(&m));
        let lines: Vec<_> = out
            .lines()
            .filter(|l| l.starts_with("network.loopback"))
            .collect();
        assert_eq!(lines.len(), 1, "exactly one rule: {out}");
        assert!(
            lines[0].contains("manifest:network.loopback"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("own namespace only"), "{}", lines[0]);

        let (m, _) = parse("[sandbox]\nname = \"lb\"\n[network]\ndefault = \"deny\"\n").unwrap();
        assert!(
            !render(&compile(&m)).contains("network.loopback"),
            "a manifest without the key renders as before"
        );
    }

    /// `add-agent-workload` 4b.6: a brokered host renders with origin
    /// `credential:broker`, naming its header and variables, and the section
    /// is absent without brokers. The provisioning policy brokers nothing.
    #[test]
    fn render_shows_brokered_hosts_with_their_origin_only_when_any() {
        let (m, _) = parse(
            "[sandbox]\nname = \"b\"\n[network]\ndefault = \"deny\"\n\
             allow = [\"api.anthropic.com\"]\n",
        )
        .unwrap();
        assert!(!render(&compile(&m)).contains("credentials.broker"));
        let broker = crate::config::BrokerDecl {
            host: "api.anthropic.com".into(),
            header: "x-api-key".into(),
            env: "ANTHROPIC_API_KEY".into(),
            endpoint_env: "ANTHROPIC_BASE_URL".into(),
            placeholder: None,
        };
        let compiled = compile(&m).with_brokers(std::slice::from_ref(&broker));
        let out = render(&compiled);
        let line = out
            .lines()
            .skip_while(|l| *l != "credentials.broker:")
            .nth(1)
            .unwrap_or_else(|| panic!("{out}"));
        assert!(line.contains("api.anthropic.com"), "{line}");
        assert!(line.contains("x-api-key"), "{line}");
        assert!(line.contains("$ANTHROPIC_BASE_URL"), "{line}");
        assert!(line.trim_end().ends_with("credential:broker"), "{line}");
        let back: crate::policy::CompiledPolicy =
            serde_json::from_str(&serde_json::to_string(&compiled).unwrap()).unwrap();
        assert_eq!(render(&back), out, "the artifact renders the same");
        assert!(compiled.for_provisioning(&[]).credentials_broker.is_empty());
    }

    #[test]
    fn render_is_deterministic() {
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        assert_eq!(render(&compile(&manifest)), render(&compile(&manifest)));
    }

    #[test]
    fn empty_section_prints_none() {
        // filesystem.allow defaults to ["."] and filesystem.read is never
        // empty since own-policy-baseline (it always carries the keeper's
        // own baseline system grants, KEEPER_SYSTEM_READ) — neither is a
        // reliable "nothing granted" case any more. network.allow_domain
        // still is: nothing populates it unless the manifest declares
        // `network.allow`.
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        let out = render(&compile(&manifest));
        assert!(out.contains("network.allow_domain:\n  (none)"));
    }

    #[test]
    fn origin_display_matches_spec_vocabulary() {
        assert_eq!(Origin::Workspace.to_string(), "workspace");
        assert_eq!(
            Origin::Manifest("ssh.forward_agent").to_string(),
            "manifest:ssh.forward_agent"
        );
        assert_eq!(Origin::Provider("flox").to_string(), "provider:flox");
        assert_eq!(Origin::Baseline.to_string(), "baseline");
    }

    /// 1.6: nothing reaches the materialization backend that its rendering
    /// leaves out. Every plan value appears, and every host with its origin.
    #[test]
    fn the_materialization_rendering_shows_everything_the_backend_gets() {
        use crate::policy::{KeychainDenial, MaterializationGrants};
        let (manifest, _) = parse("[sandbox]\nname = \"p\"\n").unwrap();
        let policy = compile(&manifest)
            .for_materialization(&MaterializationGrants {
                provider: "pixi",
                staging: "/store/pixi/obj".into(),
                temp: "/store/pixi/obj.tmp".into(),
                inputs: vec!["/store/pixi/obj.in/pixi.lock".into()],
                installer: "/opt/pixi/bin/pixi".into(),
                runtime: None,
                host_libraries: vec!["/usr/lib".into()],
                host_files: Vec::new(),
                trust_store: Vec::new(),
                project_read: None,
                lock_hosts: vec!["conda.anaconda.org".into()],
                backend_hosts: vec![("pypi", "pypi.org".into())],
                broker_hosts: vec!["private.example.com".into()],
                keychain: KeychainDenial::All,
            })
            .with_proxy_port(4242);
        let text = render_materialization(&policy, "pixi");
        let plan = policy.to_capability_plan();
        for value in plan
            .filesystem_allow
            .iter()
            .chain(&plan.filesystem_read)
            .chain(&plan.filesystem_deny)
            .chain(&plan.filesystem_write_deny)
            .chain(&plan.filesystem_metadata)
            .chain(&plan.unix_socket_bind)
            .chain(&plan.mach_lookup_deny)
            .chain(&plan.mach_lookup_allow)
        {
            assert!(text.contains(value.as_str()), "{value} missing:\n{text}");
        }
        // The baseline's metadata rule is kept, like its other rules.
        assert_eq!(
            plan.filesystem_metadata.len(),
            cfg!(target_os = "macos") as usize
        );
        assert!(text.contains("127.0.0.1:4242"), "{text}");
        assert!(text.contains(&plan.signal_mode), "{text}");
        for (host, origin) in [
            ("conda.anaconda.org", "materialization:pixi"),
            ("pypi.org", "materialization:pixi:pypi"),
            ("private.example.com", "credential:broker"),
        ] {
            assert!(
                text.lines()
                    .any(|l| l.contains(host) && l.trim_end().ends_with(origin)),
                "{host} {origin}:\n{text}"
            );
        }
        // Every listed rule carries an origin.
        for a in policy
            .filesystem_allow
            .iter()
            .chain(&policy.filesystem_read)
            .chain(&policy.network_allow_domain)
        {
            assert!(
                text.contains(&format!("{:<40} {}", a.value, a.origin)),
                "{text}"
            );
        }
    }
}
