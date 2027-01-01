# Add Phase 2 read-only UX diagnostics (`status --next`, `ssh-config --diff`, `why --exec`/`--env --recorded`, `policy --diff`)

## Why

Phase 1 (`add-ux-diagnostics`) delivered `init --print`, static `up --plan`, versioned `status --json`, bounded `logs --service`, and the fixed SSH tunnel hint. Four closely related read-only inspection gaps remain:

- `devcroft ssh-config` generates the client keypair even during a preview, writes `~/.ssh/config` non-atomically, treats an unreadable `~/.ssh/config` as an empty file, and appends a duplicate managed block when markers are malformed or ambiguous.
- `devcroft status` reports state and drift, but offers no structured, target-valid next-step recommendations that distinguish safe read-only checks from destructive recreates.
- `devcroft why` cannot inspect recorded generation environment origins without leaking values (`--env <NAME> --recorded`) or explain calculated executable provenance for known utilities (`--exec <CMD>`).
- `devcroft policy` can render a single policy, but cannot diff the recorded generation's runtime policy against the current manifest's desired runtime policy as two explicitly labeled views.

## What Changes

- Refactor `src/ssh/config.rs` around a pure `plan_managed_section` planner: refuse unreadable or ambiguous `~/.ssh/config` files rather than treating them as empty, write atomically on `--write`, and add `devcroft ssh-config --diff` which previews changes without generating keys or touching disk.
- Add `devcroft status --next` (composable with `--json`) returning target-valid, existing `devcroft` commands derived solely from `StatusView`, labeling each step's safety (`read_only`, `non_destructive`, `destructive_validate_first`) and never presenting an unvalidated recreate as safe.
- Add `devcroft why --env <NAME> --recorded` (reporting names and recorded origins only, never values) and `devcroft why --exec <CMD>` (reporting calculated provenance from recorded `base_runtime` and compiled policy with an explicit caveat that arbitrary exec also depends on cwd, per-session `PATH`, and overlays).
- Add `devcroft policy --diff [name]` comparing two explicitly labeled views — `recorded` runtime policy (from the verified generation artifact) vs `desired` runtime policy (from the current manifest after read-only trust admission) — keeping provisioning allowlists in a separate labeled section rather than mixing runtime and provisioning policies.

## Capabilities

### Modified Capabilities

- `cli`: add `ssh-config --diff`, `status --next`, `why --env <NAME> --recorded`, `why --exec <CMD>`, and `policy --diff [name]`; update `USAGE` and help tests.
- `ssh`: reject unreadable or ambiguous `~/.ssh/config` files, separate pure preview from key generation, and perform atomic `--write`.
- `policy`: add labeled runtime policy diffing between recorded and desired views.
- `lifecycle`: add `NextStep` recommendations derived from `StatusView`.

## Impact

- **SSH:** `src/ssh/config.rs`, `src/ssh/mod.rs`.
- **Lifecycle:** `src/lifecycle/status.rs`, `src/lifecycle/mod.rs`.
- **Policy:** `src/policy/render.rs`, `src/policy/mod.rs`.
- **CLI & Tests:** `src/bin/devcroft.rs`, `tests/cli_help_and_version.rs`, `tests/ux_diagnostics_phase2.rs` (new).
