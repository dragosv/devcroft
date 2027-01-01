## 1. Persist topology and expose endpoints

- [x] 1.1 Add `ServicePortBinding` and backwards-compatible `network_isolated`, `declared_ports`, and `service_port_bindings` fields to `Meta` (`src/lifecycle/state.rs`), and add `resolved_service_bindings` in `src/lifecycle/ports.rs`.
- [x] 1.2 Populate the new `Meta` fields in `src/lifecycle/up.rs` (`up_process`) and update test struct literals.
- [x] 1.3 Expose `recorded.topology` and `recorded.endpoints` in `StatusView` (`src/lifecycle/status.rs`) and render endpoints in `print_status_view` (`src/bin/devcroft.rs`), separating grant, reachability, `listener = "not_probed"`, and readiness without guessing URLs.

## 2. `status --wait`

- [x] 2.1 Implement `WaitOutcome`, `WaitSummary`, and `wait_for_services` in `src/lifecycle/status.rs` distinguishing `ready`, `started_no_probe`, `no_services`, `failed`, `supervisor_unreachable`, and `timeout`.
- [x] 2.2 Wire `--wait` and `--timeout <secs>` into `cli_status` (both text and `--json`) and update `USAGE`.

## 3. `logs --follow`

- [x] 3.1 Implement streaming `follow_logs` in `src/lifecycle/status.rs` with explicit truncate, inode-recreate, partial-line buffering, invalid-UTF-8 byte handling, missing-source refusal, and removed-source clean exit.
- [x] 3.2 Wire `--follow` / `-f` into `cli_logs` (composable with `--tail` and `--service`) and update `USAGE`.

## 4. Tests and verification

- [x] 4.1 Update `tests/cli_help_and_version.rs` for the new flags.
- [x] 4.2 Add `tests/ux_diagnostics_phase3.rs` covering persisted topology & endpoints (private namespace, shared loopback, legacy unknown), `status --wait` (`ready`, `started_no_probe`, `failed`, `supervisor_unreachable`, `timeout`, `no_services`), and `logs --follow` (truncate, recreate/inode, partial lines with `--service`, invalid UTF-8 bytes, missing initial source, removed source).
- [x] 4.3 Run `openspec validate add-ux-diagnostics-phase3 --type change --strict`, `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings`, `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, and all unit + integration tests.
