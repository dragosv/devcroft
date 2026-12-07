# Change: add-runtime-coreutils-extension

## Why

The runtime's coreutils floor (39 names, `add-own-userland`) covers what the
repository's provider hooks call. It does not cover other GNU coreutils that
build scripts, Makefiles and agents' shell commands often call: `timeout`,
`expr`, `nproc`, `sha256sum`, `base64` and similar. nix, devbox and devenv
supply them through their GNU userland (measured 2026-11-22 and 2026-11-28).
flox, mise and pixi supply only what the environment declares, so a project
there has to declare `coreutils` to get one of them. That is the declaration
`add-own-userland` set out to make unnecessary.

These names come from the same upstream, at the same pinned version, through
the same `uucore::bin!` wrapper as the floor. Adding them doesn't add a new
kind of component or process model. Each `uu_*` crate is MIT. Adding all
18 crates adds 34 transitive dependencies (`566` -> `600` in
`THIRD-PARTY-LICENSES.md`, `128` -> `131` distinct texts), and the 17 crates
admitted after Task 3.1 add 33 dependencies (`566` -> `599`), all permissive
(`MIT`, `Apache-2.0`, `CC0-1.0`, `MIT-0`, `BSD-2-Clause`, plus vendored MIT text
for `blake2b_simd 1.0.5` in `scripts/license-texts/blake2b_simd.txt`), with no
copyleft dependency.

**Task 3.1 outcome (2026-12-07):** 17 candidates admitted (`expr nproc base64 od
du install paste comm fold dd truncate printenv whoami kill sha256sum md5sum
cksum`, generation `4`, base names revision `2`); `timeout` rejected per D4
Task 2.3 after failing Topology 2 session-cancellation cleanup on macOS arm64.

## What Changes

- **Generation bump.** The runtime moves to the next generation (4 if this
  change lands before `add-runtime-git-history`, otherwise 5; generation 3 is
  `brush-core` 0.6.0) and gains the admitted names among 18 candidate uutils
  0.13.0 applets: `timeout expr nproc base64 od du install paste comm fold dd
  truncate printenv whoami kill sha256sum md5sum cksum`. The inventory, its
  count and its tests follow the admitted list.
- **`timeout` only if cleanup reaches it.** Cancelling a session must leave no
  `timeout`, child or descendant alive, whether `timeout` is the session's
  command or runs under a shell that waits for it. Otherwise `timeout` is
  rejected.
- **Next base names revision.** The base names list (revision 2 if this change
  lands before `add-runtime-git-history`, otherwise 3) adds the same admitted
  names. They
  get provenance records, Linux view links at `/bin/<name>` and
  `/usr/bin/<name>`, the macOS exec redirect, and the manifest rule that
  refuses a host-`bin` grant of a base name.
  **BREAKING (manifests only):** a non-native manifest that grants, for
  example, `/usr/bin/base64` is now refused at layer `config`, as `/usr/bin/ls`
  already is.
- **Admission by decision.** Each name is admitted by a recorded owner
  decision. It needs either evidence from the option corpus
  (`add-own-userland` 5.1) or a stated judgment that the name is cheap and
  commonly called.
- **Documentation.** `docs/base-runtime.md` publishes the new generation and
  revision, and the qualification results.

## Capabilities

### New Capabilities
- (none)

### Modified Capabilities
- `base-runtime` (defined by `add-own-userland`): the inventory and base names
  grow. The inventory requirement ("The utility inventory is qualified and
  published") asks for qualification against the options qualified workloads
  use, and no workload has recorded use of these names. Task 0.4 amends it in
  `add-own-userland`: a name admitted by recorded judgment is qualified against
  the option list its change records (design D4) until the corpus covers it.
  This change adds three requirements: the new generation's inventory,
  `timeout`'s admission condition, and the new base names revision.

## Impact

- `Cargo.toml`: one `uu_*` crate pinned `=0.13.0` per admitted name, 18 at
  most. This changes `Cargo.lock`,
  so `THIRD-PARTY-LICENSES.md` must be regenerated.
- `src/runtime/applets.rs` (inventory, and the test that fixes it at 39),
  `src/runtime/mod.rs` (`GENERATION`, `BASE_NAMES`, `BASE_NAMES_REVISION`).
- `src/runtime/namespace.rs`, `src/runtime/redirect.rs`,
  `src/runtime/provenance.rs`, `src/config/validate.rs`: these follow
  `BASE_NAMES` and need no logic change. Their tests do change. The host-tool
  check in `src/config/validate.rs` goes away with `[filesystem]` when
  `remove-manifest-filesystem` lands.
- `tests/runtime_applets.rs`, plus the provider-row provenance witness.
- `docs/base-runtime.md`, `docs/decisions.md` (the admission decision).
- Binary size: not measured. Recorded before the decision.
