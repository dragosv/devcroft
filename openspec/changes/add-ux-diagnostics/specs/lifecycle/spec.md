## ADDED Requirements

### Requirement: Bounded observation timeouts in status
Live probes executed by `status` SHALL enforce bounded timeouts so a wedged
keeper or unreachable service supervisor cannot hang status inspection. When a
live probe times out or errors, `status` SHALL report that aspect as `unknown`
with a diagnostic reason rather than collapsing it into `not_running` or `none`.

#### Scenario: Unresponsive keeper socket times out cleanly
- **WHEN** a sandbox's keeper socket accepts a connection but never responds to `Query`
- **THEN** `status` completes within the query timeout and reports the keeper observation as `unknown` with the timeout reason

#### Scenario: Unreachable service supervisor reports degraded/unreachable state
- **WHEN** a sandbox has recorded `declared_services` and the supervisor socket is missing or unreadable
- **THEN** `observed.services.state` is `"unreachable"`, `supervisor_error` names the cause, and each declared service is listed as `not_started`

### Requirement: Bounded memory log snapshots
Reading keeper or service logs for `logs` SHALL bound memory per file to a
fixed cap (4 MiB) by seeking from end-of-file when a log exceeds the cap and
aligning to the next complete line boundary.

#### Scenario: Oversized log file is tail-bounded on line boundaries
- **WHEN** a log file exceeds the 4 MiB snapshot cap
- **THEN** `logs` reads only the trailing bounded window starting at a complete line boundary and reports truncation to stderr without corrupting piped lines

### Requirement: Recorded provider provenance in Meta
New sandbox generations SHALL record the active `provider` name in `Meta` so
`status` and `up --plan` can distinguish the running generation's provider from
an edited manifest's provider. Deserializing older `Meta` records without
`provider` SHALL succeed with `provider = None`.

#### Scenario: Edited manifest provider does not overwrite recorded provider
- **WHEN** a sandbox started with provider `A` and `devcroft.toml` is later edited to provider `B`
- **THEN** `status --json` reports `recorded.provider == "A"` and `desired.provider == "B"`
