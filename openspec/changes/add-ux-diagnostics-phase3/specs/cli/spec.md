## ADDED Requirements

### Requirement: Persisted topology and structured endpoints in status
`devcroft status` and `devcroft status --json` SHALL report the sandbox's
persisted network topology (`"private_namespace"`, `"shared_loopback"`, or
`"unknown"` for legacy records) and structured endpoints that keep grant
details, reachability topology, listener observation (`"not_probed"`), and
service readiness separate. Endpoints SHALL NOT infer URL schemes or live
reachability from port numbers.

#### Scenario: Private-namespace endpoint includes valid OpenSSH tunnel hint and no guessed URL
- **WHEN** `devcroft status --json` runs on a sandbox with `network_isolated = true` and a declared or service-bound port
- **THEN** `recorded.topology` is `"private_namespace"`, the endpoint reports `reachability = "namespace_local_via_ssh_tunnel"`, `listener = "not_probed"`, `tunnel_hint = "ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft"`, and no guessed URL scheme

#### Scenario: Legacy Meta without network_isolated reports unknown topology
- **WHEN** `devcroft status --json` reads a legacy `Meta` without `network_isolated`
- **THEN** `recorded.topology` is `"unknown"` and endpoint `reachability` is `"unknown"` rather than inferred

### Requirement: status --wait distinguishes readiness outcomes
The system SHALL provide `devcroft status [name | --sandbox <name>] --wait [--timeout <secs>] [--json]`,
which waits up to the timeout and distinguishes `ready`, `started_no_probe`,
`no_services`, `failed`, `supervisor_unreachable`, and `timeout`.

#### Scenario: Running services without probes report started_no_probe rather than ready
- **WHEN** `devcroft status --wait --json` observes running services that declare no readiness probe
- **THEN** it exits 0 with `wait.outcome == "started_no_probe"` (distinct from `"ready"`)

#### Scenario: Running services with passing probes report ready
- **WHEN** `devcroft status --wait --json` observes running services whose readiness probes report ready
- **THEN** it exits 0 with `wait.outcome == "ready"`

#### Scenario: Failed service or unreachable supervisor reports distinct non-zero outcome
- **WHEN** a service fails or the supervisor is unreachable on a stopped/broken sandbox
- **THEN** `devcroft status --wait --json` reports `wait.outcome == "failed"` (exit 1) or `"supervisor_unreachable"` (exit 5)

#### Scenario: Unready service past timeout reports timeout
- **WHEN** a probed service remains `not_ready` past `--timeout`
- **THEN** `devcroft status --wait --json` exits 1 with `wait.outcome == "timeout"`

### Requirement: logs --follow streaming with explicit file-lifecycle semantics
The system SHALL provide `devcroft logs [name] [--tail N] [--service <service>] [--follow | -f]`,
which streams complete lines with explicit handling for truncation, inode
recreation, partial lines, invalid UTF-8 bytes, and missing or removed sources.

#### Scenario: Truncated and recreated log files are detected and followed
- **WHEN** a followed log file is truncated in place or replaced with a new inode
- **THEN** `devcroft logs --follow` emits a diagnostic note to stderr, resets to offset 0 on the current inode, and streams the new lines without losing complete lines

#### Scenario: Partial lines are buffered until newline and filtered cleanly with --service
- **WHEN** a writer flushes half of a service log line and later appends the remainder with `\n`
- **THEN** `devcroft logs --service <svc> --follow` waits for the full line before running verified attribution and emits only complete attributed lines

#### Scenario: Removed source stops follow cleanly and missing initial source fails
- **WHEN** the target log source is missing at start
- **THEN** `devcroft logs --follow` fails explicitly (never falling back to keeper logs under `--service`)
- **AND** when a followed file is later removed, it prints a stderr note and exits 0
