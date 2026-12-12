## Why

A developer inside a sandbox can't add a tool without editing the project's
declarative environment and running `up --recreate`. For the common case
("I need `jq` or `gh` for this session"), that's the wrong cost. Homebrew is
the familiar answer: most of its installs are on macOS. devcroft should offer
it in every sandbox, whatever the provider, on macOS and Linux, in 1.0.

`docs/decisions.md` rejects Homebrew as a **provider**, and that rejection
stands: Homebrew can't reproduce a project environment. This change adds
something else. It's a **personal, mutable layer per sandbox**, on top of the
reproducible project environment, with its own policy origin. It is never the
project environment. Two spikes show that it can work without host tools and
without weakening the boundary.

- **The zerobrew signer spike** (`spikes/zerobrew-signer`) installed
  `jq` + `oniguruma` on macOS with no host `codesign`.
- **The `research-brew` grant** (commit `b469932`) ran the install from inside
  a sandbox, through the egress proxy, into a per-sandbox prefix that a second
  sandbox couldn't read.

## What Changes

- **A `brew` applet in devcroft's runtime.** It links zerobrew as a library
  and supports `install`, `uninstall`, `list` and `info`. It installs only
  bottles; a plan that needs a source build is refused. It runs inside the
  session's boundary with the session's authority, and nothing runs host-side.
- **A per-sandbox prefix `/opt/zb/<id>` on macOS**, at most 12 characters, so
  every bottle relocation fits in place. It's granted read-write with the new
  origin `brew:prefix`. The Linux prefix location is decided by the Linux
  qualification task.
- **An ad-hoc re-signer, macOS only.** It's visible only to the applet's own
  process, never to the session. After every install, the applet checks every
  Mach-O itself. If that check fails, the applet rolls back the plan's kegs and
  names the file. zerobrew's own failure path only logs a warning, which
  isn't enough.
- **A predictable prefix state.** A failed install or post-install rolls back.
  `uninstall` refuses a formula that others depend on, and every operation that
  changes the prefix takes one lock.
- **`PATH`.** The prefix's `bin` comes after the project's entries and before
  the shell and runtime directories, so the project environment wins over the
  personal layer. **BREAKING for `remove-tooling-layer`'s PATH requirement**,
  which this change amends by an explicit task.
- **Lifecycle.** `down` and `up` keep the prefix. `up --recreate` and `rm`
  wipe it, because the layer is per sandbox and isn't restorable from a lock.
- **Network.** In a sandbox with a prefix, brew's hosts (an exact, measured
  list) are allowed by default with the new origin `brew:network`, so
  `brew install` works in a project that denies everything else. A project
  opts out with the new manifest key `[network] brew = false`.
- **`status`, `why` and `policy --render`.** They show the prefix, its origin
  and the installed formulae, marked as a non-reproducible personal layer.
- **Framing and documentation.** The change amends the non-goal "no
  non-reproducible escape hatch" in `openspec/config.yaml` and the matching
  framing rule in `AGENTS.md`, so that they name this layer. It also updates
  "Rejected: Homebrew" in `docs/decisions.md` (still rejected as a provider),
  amends the 1.0 section of `docs/roadmap.md` and `prepare-v1-release`, and
  records the technique in `docs/prior-art.md`.
- **The `research-brew` feature gate** stays until macOS and Linux qualify.
  Then it's removed.

## Capabilities

### New Capabilities
- `brew-layer`: The `brew` applet and its commands, refusing source builds,
  the per-sandbox prefix and root, the signer and self-verification on macOS,
  rollback, `uninstall` rules, the lock, the network contract and what
  `status` reports.

### Modified Capabilities
<!-- openspec/specs/ is empty; the base specs live in add-mvp-core. These are
     ADDED requirements against those capabilities, plus one explicit task
     that amends remove-tooling-layer's PATH requirement. -->
- `policy`: The origin `brew:prefix`, a read-write grant that also allows exec,
  and when it's compiled. The origin `brew:network` for brew's hosts.
- `config`: The manifest key `[network] brew` (boolean, default `true`).
- `lifecycle`: The prefix is created at `up`, kept across `down` and `up`, and
  wiped on `up --recreate` and `rm`. It also sets the prefix's place in
  `PATH`.

## Impact

- **Code:**
  - `src/brew_prefix.rs` (exists, behind `research-brew`), `src/lifecycle/up.rs`,
    `src/lifecycle/terminate.rs`, `src/runtime/applets.rs` (new applet and a new
    runtime generation), `src/policy/`, `src/bin/devcroft.rs`
    (`status` and `policy --render`).
  - A new `src/brew/` module for the applet, the signer and the verification.
- **Dependencies:**
  - `zb_io` and `zb_core` as a git dependency pinned to a revision.
    `cargo publish` refuses git dependencies, so delivery needs either published
    crates or a vendored copy. That's an open decision in `design.md`.
  - zerobrew builds with Rust 1.96. devcroft's `rust-version` was raised to
    1.96 ahead of the gate's removal (owner, 2026-12-12).
  - `THIRD-PARTY-LICENSES.md` gains zerobrew (MIT/Apache-2.0) and Homebrew's
    BSD-2-Clause notice.
- **Host prerequisite:** the owner creates `/opt/zb` once
  (`sudo mkdir /opt/zb && sudo chown $USER /opt/zb`). Without it, `up` prints
  one warning and there's no `brew`.
- **Docs:** `docs/decisions.md`, `docs/roadmap.md`, `docs/known-gaps.md`,
  `docs/threat-model.md`, `docs/invariants.md`, `docs/prior-art.md`,
  `AGENTS.md`, `openspec/config.yaml` and `README.md` (one usage line).
- **Other changes:** `remove-tooling-layer` (PATH requirement) and
  `prepare-v1-release` (the 1.0 surface and gate).
