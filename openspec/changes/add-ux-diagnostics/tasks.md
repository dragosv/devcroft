## 1. Tunnel hint fix

- [x] 1.1 Update `src/lifecycle/up.rs` (the `network.services.<name>.expose` refusal and the private-namespace startup note) to suggest `ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft` instead of `devcroft ssh -L`.
- [x] 1.2 Close the tunnel-hint entry in `docs/known-gaps.md` and mark `prepare-v1-release` task 4.3 complete.
- [x] 1.3 Add unit/integration tests confirming the emitted messages use `ssh -L ... -N <name>.devcroft` and never `devcroft ssh -L`.

## 2. Bounded logs and `logs --service`

- [x] 2.1 Add a bounded tail reader (`MAX_LOG_READ_BYTES = 4 MiB`, line-boundary aligned) in `src/lifecycle/status.rs` used by `logs` and `logs --service`.
- [x] 2.2 Implement verified per-service line attribution (`<name> | `, `[<name>] `, and logfmt `process=<name>` / `process="<name>"`, ANSI-stripped for matching only, rejecting substring false positives) and `logs_service_bytes` validating against `Meta.declared_services`.
- [x] 2.3 Wire `--service <service>` (and `--service=`, `--tail=`) into `cli_logs`, update `USAGE`, and preserve TTY escaping vs raw piped output.
- [x] 2.4 Test unknown service refusal (exit 2), verified attribution vs false positives, missing `services.log`, `--tail`, and oversized log truncation.

## 3. Pure `init` generator and `init --print`

- [x] 3.1 Refactor `cli_init` into a pure `InitPlan` generator with zero filesystem writes, shared by both `init` and `init --print`.
- [x] 3.2 Wire `--print` into `cli_init` (stdout = exact `devcroft.toml`, stderr = advisory notes; succeeds when `devcroft.toml` already exists; validates `--agent claude-code` without writing) and update `USAGE`.
- [x] 3.3 Test zero writes on `init --print`, byte-for-byte parity against real `init`, existing-manifest behavior, and `--print --agent claude-code`.

## 4. Static read-only `up --plan`

- [x] 4.1 Add `src/lifecycle/plan.rs` implementing `plan_up` with zero side effects (no provider, hooks, credential commands, locks, leases, sweeps, trust mutations, state dirs, or port binds).
- [x] 4.2 Classify `create`, `start_existing`, `reuse_healthy`, `recover_stale`, `recreate`, and `refuse`; render `declared`, `recorded`, and `unknown_until_resolution` sections clearly; label command-backed and candidate agent brokers unverified.
- [x] 4.3 Wire `--plan` into `cli_up` and update `USAGE`.
- [x] 4.4 Test all plan actions, read-only guarantee (no state dir, no lock file, no trust mutation, no broker command execution), and refusal exit codes.

## 5. Versioned `status --json` DTO and shared view

- [x] 5.1 Add `#[serde(default, skip_serializing_if = "Option::is_none")] pub provider: Option<String>` to `Meta` and populate it on `up`.
- [x] 5.2 Add bounded `KEEPER_QUERY_TIMEOUT` to `query_keeper` (and `health` socket connect/probe) so wedged keepers report `unknown` instead of hanging.
- [x] 5.3 Implement `StatusView` (`schema_version = 1`, `desired`, `recorded`, `observed`) in `src/lifecycle/status.rs`, never serializing `Meta` or `proxy_token`, and refactor `cli_status` so text and `--json` share one view and explicit-name queries work when a checkout moved or its manifest is invalid.
- [x] 5.4 Wire `--json` into `cli_status` and update `USAGE` and `tests/cli_help_and_version.rs`.
- [x] 5.5 Test single JSON document on stdout, `proxy_token` exclusion, legacy `Meta` (no backfill of `recorded.provider`), moved/invalid manifest by name, unreadable `meta.json`, unreachable supervisor, and wedged keeper socket timeout.

## 6. Verification

- [x] 6.1 Run `openspec validate add-ux-diagnostics --type change --strict`.
- [x] 6.2 Run `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings`, `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, `cargo test --locked --test cli_help_and_version`, and all new and affected tests.
