# Remove the user tooling layer

## Why

The tooling layer (`[tools]` in the user configuration, `up --tools <dir>`)
composes a second, user-declared environment into every sandbox the user brings
up. As built, it's sound: user-declared, closure-tier, locked, read-only, and it
contributes `PATH` entries only (`src/tooling.rs`), with origin
`tools:<provider>`. It's removed because devcroft no longer wants to maintain a
second general-purpose environment, not because of a flaw in that contract:

- **One project environment.** Project commands resolve from the project's lock
  and devcroft's runtime. A personal tool can no longer shadow or stand in for a
  project tool. A command the project needs is declared in its environment, and
  one that neither the environment nor the runtime provides is missing,
  visibly.
- **Less lifecycle and policy.** The second resolution, its fingerprint and
  staleness, the `tools:` grants, shadow reporting and per-user `PATH`
  differences all leave `up`, `status`, `doctor`, `policy --render` and `why`.
- **Agents without a second toolchain.** `add-agent-packages` starts a verified
  agent by absolute path and adds nothing to `PATH`, so a user doesn't build a
  flox, nix, devbox or devenv environment just to run an agent.
- **One artifact list for every backend.** The process backend and a future
  microVM backend both materialize the project environment, devcroft's runtime
  and the selected agent package. This change doesn't implement or qualify a
  microVM backend.

It complements `remove-manifest-filesystem`. Owner decision, 2026-12-04.

## What Changes

- **BREAKING** Remove `[tools]` from the user configuration schema and
  `--tools <dir>` / `--tools=<dir>` from `up`. Remove the layer's resolution,
  its `PATH` composition, `tools:<provider>` grants, its fingerprint, staleness
  and selection, and its reporting in `up`, `status`, `doctor` and the docs, for
  every new generation.
- A user configuration that still has `[tools]`, in any form, parses, so
  `[credentials]` keeps working for `why`. Every command that would build a new
  generation refuses it at layer `config` (exit code 2): `up --recreate`, `up`
  on a stopped or missing sandbox, `devcroft agent run` before it starts one,
  and the automatic start in `exec`, `shell`, `proxy` and `ssh` when the
  sandbox isn't healthy. The message names the removal and the replacements: an
  agent package (`devcroft agent`) or a dependency in the project's
  environment. A plain `up` on a healthy sandbox reports it already up, as
  `validate-before-recreate` requires. `down`, `rm`, `logs`, `status`,
  `policy --render`, `why`, every `fleet` command and attaching to a healthy
  sandbox are unaffected. `--no-up` still attaches without a start.
- `doctor` reports a legacy `[tools]` as one `FAIL` line that names the fix, and
  resolves nothing.
- `up` refuses any argument that starts with `-` and isn't one of its flags,
  instead of reading it as a sandbox name. `--tools` gets a message that names
  the removal.
- A running generation keeps its `PATH` and policy until it's recreated.
  `Meta.tools` and `Origin::Tools` stay readable for legacy generations:
  `status` and a plain `up` name the layer as legacy without resolving it, and
  `policy --render` and `why` show its `tools:<provider>` grants from the
  recorded policy.
- A new generation's `PATH` is the project's reachable entries, then the POSIX
  shell's directory, then devcroft's runtime.
- Nothing replaces the layer. There's no `devcroft host exec`, no `exec` flag
  that injects a host binary, no persistent or per-session tool grant, no
  artifact-tier or user-recipe layer, and no fallback to the host's `PATH`.
- **Sequencing:** the amendments to other changes land now. Implementation
  waits until `add-agent-packages` passes its acceptance (design D7).

## Capabilities

### New Capabilities

- (none)

### Modified Capabilities

- `config` (`add-agent-workload`): the user configuration has no tooling layer,
  and a legacy `[tools]` is refused for new generations.
- `cli` (`add-mvp-core`, `add-agent-workload`): `up`'s flags, `doctor` and
  `status`.
- `lifecycle` (`add-agent-workload`): what a new generation composes, and how a
  running legacy generation is treated.
- `policy` (`add-mvp-core`): no `tools:` origin in new policies.
- `tooling` (`add-agent-workload`): retired. This change supersedes every one
  of its requirements, and task 1.1 marks them.

## Impact

- **Code:** `src/tooling.rs`, `src/config/user.rs`, `src/config/mod.rs`
  (`ToolsInManifest` message), `src/bin/devcroft.rs` (`USAGE`, `cli_up`,
  `take_tools_flag`, `select_tools_layer`, `print_tools_layer`,
  `print_tools_status`, `doctor_tools`, `maybe_auto_up`),
  `src/lifecycle/{up,state,status}.rs`, `src/policy/mod.rs`
  (`with_tools_grants`, `Origin::Tools`), `src/provider/mod.rs`
  (`ProviderError::ToolsLayer`), and `agent run` once `add-agent-packages`
  ships it.
- **Tests:** `tests/tooling_layer.rs` (20 tests), and the other test files that
  mention the layer: `flox_derived_env`, `devbox_provider_e2e`,
  `provisioning_runs_no_project_code`, `port_allocation_e2e`, `services_e2e`,
  `devenv_provider_e2e`, `init_and_doctor_cli`, `devenv_capture_contract`,
  `matrix_lifecycle`.
- **Docs:** `README.md` (the coding agents paragraph),
  `docs/{decisions,invariants,known-gaps,agents}.md`.
- **Other changes, amended by explicit tasks:** `add-agent-workload`,
  `add-agent-packages`, `add-agent-executor`, `add-file-only-workflow`,
  `add-linux-agent-fleet`, `prepare-v1-release`.
- **Not affected:** `[tools]` in `mise.toml` (`add-mise-provider`,
  `add-mise-daemons`, `add-mise-aqua-github-backends`) and `.prototools`
  (`add-proto-provider`). Those belong to the provider's own files, not to
  devcroft's user configuration.
