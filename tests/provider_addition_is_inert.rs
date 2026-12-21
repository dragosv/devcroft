//! config spec (add-devenv-provider): "Adding a provider does not change
//! any other manifest".
//!
//! A new `env.provider` value is only additive if a manifest that does not
//! name it compiles to exactly what it compiled to before. That is easy to
//! claim and easy to break — a baseline rule reordered while adding a
//! provider changes every sandbox on the host, and nothing else in the
//! suite would notice, because every other policy test asserts properties
//! rather than the whole compiled artifact.
//!
//! So this pins the artifact itself. The golden below was produced by the
//! commit *before* `devenv` existed as a provider and re-checked against
//! the current tree; a diff here means a change intended for one provider
//! reached the policy every other manifest gets.
//!
//! **Updated once since, deliberately.** Granting a temporary directory
//! in the baseline (`policy::SANDBOX_TEMP_DIR`) changes what *every*
//! sandbox gets, so this golden legitimately moved — by exactly four
//! lines, which is how that change was confirmed to touch nothing else.
//! A golden pinning the whole artifact is supposed to break when the
//! baseline changes. What it must never do is break silently, or by more
//! than the change explains.
//!
//! **And once more for a shape change** (`add-port-allocation`): the
//! compiled policy gained `allocations`, which is empty for any manifest
//! declaring no service ports, this one included. One line in each golden,
//! and no rule moved. That commit left both goldens behind, so this test
//! failed on every platform until it was noticed.
//!
//! **And once more, the same way** (`allow-loopback-ephemeral-ports`): the
//! compiled policy gained `network_loopback_any`, `false` for any manifest
//! that does not set `network.loopback = "any"`. One line in each golden;
//! no rule moved. This golden is the `Debug` form, so it shows the field.
//! `profile.json` does not: the field is skipped when false, which
//! `policy::capability_set::tests::loopback_key_leaves_an_unset_profile_byte_identical`
//! asserts.
//!
//! **And once more, a shape change again** (`add-runtime-provenance`): the
//! compiled policy gained `base_runtime`, a reporting record `up` folds in
//! and `compile` leaves `None`. One line in each golden; no rule moved, and
//! `profile.json` omits the field when absent.
//!
//! **And once more, a baseline change** (`fix-macos-agent-baseline`): on
//! macOS `/etc` fills the new `filesystem_metadata` list (six lines), and on
//! Linux the list is empty (one line). No other rule moved.
//!
//! **And once more, a shape change** (`add-manifest-approval`): the compiled
//! policy gained `filesystem_mask`, `filesystem_readonly_protect`,
//! `not_applied`, and `provisioning_network_allow`, all empty here. Four
//! lines in each golden; no rule moved.

use devcroft::policy::compile;

/// Updated for `remove-manifest-filesystem`: `[filesystem]` was removed,
/// so `.` carries `Origin::Workspace` and there is no `filesystem.read` entry.
const MANIFEST: &str = r#"
[sandbox]
name = "inert"

[env]
provider = "flox"

[network]
default = "deny"
allow = ["api.example.com", "crates.io"]
"#;

#[test]
fn a_manifest_that_does_not_name_devenv_compiles_exactly_as_before() {
    let (manifest, warnings) = devcroft::config::parse(MANIFEST).expect("manifest parses");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

    let rendered = format!("{:#?}", compile(&manifest));
    // One golden per platform, because the baseline is platform-split
    // (`policy::KEEPER_SYSTEM_READ`/`KEEPER_SYSTEM_READWRITE`): the file
    // was first recorded on macOS and the test had never run on Linux
    // until CI did — the first run there failed on `/dev/pts` vs
    // `/dev/ptmx`. The Linux file is the macOS one with exactly those two
    // constant blocks swapped; `compile` is otherwise platform-blind.
    #[cfg(target_os = "macos")]
    let golden = include_str!("golden/policy_without_devenv.macos.txt");
    #[cfg(not(target_os = "macos"))]
    let golden = include_str!("golden/policy_without_devenv.linux.txt");

    assert_eq!(
        rendered.trim(),
        golden.trim(),
        "compiling a manifest that names another provider must produce byte-identical \
         output; adding a provider is additive or it is not additive"
    );
}
