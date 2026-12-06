# Remove `[filesystem]` from `devcroft.toml`

## Why

`[filesystem]` lets a committed manifest widen the sandbox past the workspace.
A read grant can expose local data, credentials included when the grant takes
effect. A write grant can change files outside the project. The sandbox's own
`HOME` and scratch remove the reason to grant the host's equivalents, but they
don't cancel a grant the manifest writes, and a user's approval doesn't reduce
what the grant does. A host path is also not pinned by the checkout or the
lock: `/opt/reference-data` can change between two runs or be missing on
another machine.

The section also does less than it appears to:

- The workspace grant is the section's default, `allow = ["."]`
  (`src/config/mod.rs`), compiled with origin `manifest:filesystem.allow`.
  Deleting the struct alone would delete the workspace grant.
- `deny` never reaches the backend. A deny outside every grant fails at parse
  (`UselessDeny`). A deny inside a grant, an exact match included, fails at `up`
  and `policy --render` on both platforms (`DenyOverlapsAllow`). No non-empty
  `deny` compiles today, so removing it removes no enforced restriction.
- Four samples write `allow = [".", "/tmp"]`, which on macOS grants the host's
  real `/tmp` read-write.

Owner decision, 2026-12-04.

## What Changes

- **BREAKING** `devcroft.toml` no longer accepts `[filesystem]` (`allow`,
  `read`, `deny`). A manifest that contains the table in any form (empty,
  `allow = ["."]` only, deny-only) is refused at layer `config` (exit code 2) by
  every command that builds or inspects a generation from it. The message says
  what was removed, that the workspace needs no grant, and that data from
  outside the workspace comes in as a versioned input: an immutable commit or a
  content digest. It names no other way to grant a path. Nothing replaces the
  section: no flag, no user-configuration key, no exception after
  `devcroft trust`.
- The workspace grant becomes devcroft's own rule: the project root,
  read-write, origin `workspace`, compiled in every session policy. For a
  fleet agent it's the agent's clone, at `/workspace` under a minimal root and
  at its host path under `--host-root`. Baseline denials and the read-only
  `.devcroft/<name>/` rule still win over it. Confined materialization keeps
  its own policy and contract. A project root that equals, contains or lies
  inside a baseline-denied path is refused, whether or not that path exists
  yet.
- After every grant is composed, devcroft checks the effective grants again,
  by canonical path, and refuses any that overlaps a baseline denial before the
  policy reaches the backend.
- The trust store stops granting the file the provider's environment names.
  The sandbox gets a bundle devcroft writes from the certificates it parsed
  from that file.
- Known credential directories are denied unconditionally. The "unless
  granted" condition goes, and so do the checks that existed only to guard
  manifest grants: the sensitive-path warning, the host-tool-grant refusal
  (`add-own-userland` 3.5), the useless-deny and invalid-path checks, and the
  symlink-escape check, which can't fire once `.` is the only project-relative
  rule.
- Teardown and attach work with a legacy manifest. Implicit name resolution
  reads only `[sandbox].name`, so `down`, `rm`, `logs`, and `exec`, `shell`,
  `ssh` or `proxy` against a healthy sandbox parse nothing else, and neither
  does any `fleet` subcommand other than `fleet up`. A running
  generation keeps its policy until `up --recreate`, and `status` and `up` say
  so. `why` answers from that generation's recorded artifact. When the
  artifact can't be verified, `why` answers `UNKNOWN`, and `status` and `up`
  say they can't confirm the migration.
- `init` stops writing the commented `[filesystem]` example. The trust-store
  refusal, the macOS `/tmp` note, the provisioning-hook failure, the
  unreachable `PATH` warning and the Claude Code hook's policy description stop
  suggesting `[filesystem]`.
- The invariant is stated precisely: **no key in `devcroft.toml` names a host
  path to grant.** Grants whose path devcroft derives itself stay, each with
  its own origin, a fixed check and a row in `docs/invariants.md`.
  `[ssh] forward_agent`, a boolean that selects the host's `SSH_AUTH_SOCK`,
  keeps its `manifest:ssh.forward_agent` origin and gets that row.
- Samples, fixtures, tests and docs migrate in this change, not after it.

## Capabilities

### New Capabilities

- (none)

### Modified Capabilities

- `config` (`add-mvp-core`): the schema loses `[filesystem]`, a legacy table is
  refused, and implicit name resolution reads only the name.
- `policy` (`add-mvp-core`): the workspace grant is a base rule of the session
  policy, with origin `workspace`. Effective grants are checked against the
  baseline denials before the backend. Credential directories are denied
  unconditionally. Every path-bearing grant has an origin devcroft owns, and
  the trust-store grant names a bundle devcroft writes.
- `cli` (`add-mvp-core`): `init`'s template, and `status`, `up` and `why`
  naming a generation that still carries removed rules, or saying they can't
  tell.

## Impact

- **Code:** `src/config/{mod,validate}.rs` (`Filesystem`, `check_filesystem`,
  `check_host_tool_grants`, `Warning::SensitivePath`,
  `ConfigError::{InvalidPath, UselessDeny, HostToolGrant}`),
  `src/policy/{mod,capability_set,render,why}.rs` (`Origin::Workspace`,
  `SENSITIVE_PATHS`, `SymlinkEscapesProjectRoot`), `src/bin/devcroft.rs`
  (`resolve_sandbox_name`, `init`, `status`, `up`, `cli_fleet_linux`, the
  `policy --render` fidelity), `src/trust_store.rs`,
  `src/lifecycle/{up,attribution}.rs`, `src/agent_hook.rs`,
  `src/fleet/{mount,supervisor}.rs`.
- **Samples:** the nine `samples/*/devcroft.toml` that write the table or
  carry it commented.
- **Tests:** 23 files under `tests/` use the keys. `symlink_escape_cli.rs`,
  `data_dir_grant_cli.rs` and `config_warnings_cli.rs` test behavior this
  change removes.
- **Docs:** `README.md`, `AGENTS.md`, `openspec/config.yaml`,
  `docs/{invariants,decisions,known-gaps,base-runtime,ssh-validation,comparison,threat-model}.md`,
  `samples/README.md`.
- **Other changes, amended by explicit tasks:** `add-mvp-core`,
  `add-manifest-approval`, `add-file-only-workflow`, `add-pixi-macos-sdkroot`,
  `add-agent-executor`, `add-agent-packages`, `add-own-userland`, `add-runtime-coreutils-extension`,
  `add-runtime-git-history`, `add-sandbox-identity`, `prepare-v1-release`.
- **Regression, recorded rather than fixed:** git inside a linked worktree's
  sandbox can't reach the worktree's gitdir, which lies outside the root.
  `[filesystem]` was the only way to grant it (design D10).
