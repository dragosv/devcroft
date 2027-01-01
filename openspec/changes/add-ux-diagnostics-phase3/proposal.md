# Persist resolved network topology/endpoints, add `status --wait`, and add `logs --follow`

## Why

Phases 1 and 2 delivered read-only planning, versioned `status --json`, `status --next`, bounded `logs --service`, `ssh-config --diff`, `why --env --recorded`/`--exec`, and `policy --diff`. Three operational UX gaps remain from the diagnostic design:

- `Meta` does not persist whether a sandbox actually received its own private network namespace (`isolate_network`) or the complete resolved service-to-port mapping alongside declared ports. Without that persisted topology, `status` cannot tell a user whether a port is reachable on host loopback or only via an OpenSSH tunnel without guessing, and must keep grant, listener observation, and service readiness distinct.
- Waiting for services to become ready has no CLI command that distinguishes `ready`, `started_no_probe`, `supervisor_unreachable`, `failed`, `timeout`, and `no_services`.
- `logs` supports only static snapshots; streaming follow (`--follow` / `-f`) requires explicit semantics for file truncation, inode recreation/rotation, partial lines, invalid UTF-8 bytes, and missing sources.

## What Changes

- Persist `network_isolated: Option<bool>`, `declared_ports: Vec<u16>`, and `service_port_bindings: Vec<ServicePortBinding>` in `Meta` (backwards-compatible `#[serde(default)]`; legacy records report topology `"unknown"`, never inferred).
- Surface `recorded.topology` and `recorded.endpoints` in `StatusView` (both text and `status --json`), separating grant/port mapping, reachability topology, listener status (`"not_probed"`), and live service readiness — never inferring URL schemes or reachability from port numbers.
- Add `devcroft status [name | --sandbox <name>] --wait [--timeout <secs>] [--json]` polling service readiness with a bounded deadline and reporting distinct outcomes (`ready`, `started_no_probe`, `supervisor_unreachable`, `failed`, `timeout`, `no_services`) and deterministic exit codes.
- Add `devcroft logs [name] [--tail N] [--service <service>] [--follow | -f]` with explicit truncate, inode-recreate, partial-line buffering, raw/escaped byte handling, and missing-source semantics.

## Capabilities

### Modified Capabilities

- `cli`: add `status --wait [--timeout <secs>]`, `logs --follow` / `-f`, and endpoint/topology display in `status`; update `USAGE` and help tests.
- `lifecycle`: persist resolved network topology and service-port bindings in `Meta`, add `wait_for_services`, and add streaming `logs_follow` with explicit truncate/recreate/partial-line/missing-source semantics.

## Impact

- **Lifecycle:** `src/lifecycle/state.rs`, `src/lifecycle/up.rs`, `src/lifecycle/ports.rs`, `src/lifecycle/status.rs`, `src/lifecycle/mod.rs`.
- **CLI & Tests:** `src/bin/devcroft.rs`, `tests/cli_help_and_version.rs`, `tests/ux_diagnostics_phase3.rs` (new).
