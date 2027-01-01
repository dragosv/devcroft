# Add read-only diagnostics, static startup planning, and bounded service logs

## Why

Inspecting what devcroft would generate, what `up` would do, what a sandbox actually recorded versus what is currently observed, and what one supervised service logged still requires guesswork or side effects:

- `up` prints `devcroft ssh -L <local>:127.0.0.1:<port> <name>` when a sandbox has its own network namespace, a command `devcroft ssh` rejects.
- `logs` reads the full keeper and service log files into memory and offers no verified per-service filter.
- `init` writes `devcroft.toml`, `.gitignore`, and optional agent hook files directly with no pure preview mode.
- `up` has no static, side-effect-free plan mode that separates declared configuration, recorded generation state, and facts unknown until provider resolution.
- `status` emits only human text, fails when queried by name after a checkout moves or its manifest becomes invalid, has no read timeout on the keeper query socket, and has no versioned machine-readable DTO separate from internal `Meta` (which holds `proxy_token`).

## What Changes

- Fix `up`'s tunnel hint in both the network-namespace note and the `network.services.<name>.expose` refusal to suggest `ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft`, and close the matching known gap.
- Bound log reads in memory for `logs`, and add `devcroft logs [name] [--tail N] [--service <service>]` for a verified-attribution snapshot of one declared service's lines.
- Extract a pure `init` planner and add `devcroft init --print` to preview the exact `devcroft.toml` bytes on stdout without writing `devcroft.toml`, `.gitignore`, or agent hook files.
- Add `devcroft up --plan` to compute and render a static, read-only plan that distinguishes `create`, `start_existing`, `reuse_healthy`, `recover_stale`, `recreate`, and `refuse`, separates `declared`, `recorded`, and `unknown_until_resolution`, and never invokes providers, hooks, credential commands, state/lock writes, or port reservations.
- Add `devcroft status --json` backed by a versioned public DTO (`schema_version = 1`) with `desired`, `recorded`, and `observed` sections, stable state codes, explicit `unknown` versus `absent`, bounded observation timeouts, and a single shared view backing both text and JSON output. Record the active provider in `Meta` for new generations without backfilling legacy records from the current manifest, allow read-only `status <name>` when the checkout moved or the manifest is invalid, and never serialize `Meta` or `proxy_token`.

## Capabilities

### Modified Capabilities

- `cli`: add `init --print`, `up --plan`, `status --json`, and `logs --service <service>`, update `USAGE` and help tests, and fix `up`'s SSH tunnel hint.
- `lifecycle`: add static `plan_up`, versioned `StatusView` (shared by text and JSON, bounded keeper query timeout, explicit `provider` recorded in `Meta`), and bounded, verified-attribution service log snapshots.

## Impact

- **CLI:** `src/bin/devcroft.rs` (`USAGE`, `cli_init`, `cli_up`, `cli_status`, `cli_logs`), `tests/cli_help_and_version.rs`.
- **Lifecycle:** `src/lifecycle/plan.rs` (new), `src/lifecycle/status.rs`, `src/lifecycle/state.rs`, `src/lifecycle/up.rs`, `src/lifecycle/mod.rs`.
- **Docs:** `docs/known-gaps.md`, `openspec/changes/prepare-v1-release/tasks.md` (task 4.3).
