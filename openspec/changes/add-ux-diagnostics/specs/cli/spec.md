## ADDED Requirements

### Requirement: init --print pure preview
The system SHALL provide `devcroft init --print`, which runs the same pure
manifest generator as `devcroft init` and prints the exact `devcroft.toml`
bytes to stdout without creating or modifying `devcroft.toml`, `.gitignore`,
or any agent hook files. Advisory notes and preview details SHALL go to stderr.
`devcroft init --print` SHALL succeed even when `devcroft.toml` already exists.

#### Scenario: Preview matches real init byte-for-byte with zero writes
- **WHEN** `devcroft init --print` runs in a project directory without `devcroft.toml`
- **THEN** it exits 0, prints the generated `devcroft.toml` to stdout, creates no files (`devcroft.toml`, `.gitignore`, `.claude/`), and running `devcroft init` afterwards writes the exact same bytes

#### Scenario: Preview with existing manifest does not overwrite or fail
- **WHEN** `devcroft init --print` runs in a directory that already has `devcroft.toml`
- **THEN** it exits 0, prints the generated preview to stdout, and leaves the existing `devcroft.toml` unchanged

#### Scenario: Preview with --agent claude-code validates without writing
- **WHEN** `devcroft init --print --agent claude-code` runs in a project directory
- **THEN** it validates `.claude/settings.json` if present (exiting 2 on invalid JSON), writes no files, and prints the `devcroft.toml` preview on stdout

### Requirement: up --plan static read-only preview
The system SHALL provide `devcroft up --plan` accepting the same targeting and
selection flags as `devcroft up`. `up --plan` SHALL compute and print a static,
read-only plan without invoking any provider binary, executing hooks, running
credential commands, acquiring lifecycle locks, sweeping artifact stores,
mutating trust approval records, creating state directories, or binding ports.
It SHALL classify the planned action as one of `create`, `start_existing`,
`reuse_healthy`, `recover_stale`, `recreate`, or `refuse`, and SHALL separate
`declared`, `recorded`, and `unknown_until_resolution` sections.

#### Scenario: Static plan on a new checkout creates no state
- **WHEN** `devcroft up --plan` runs in a checkout with no prior sandbox state
- **THEN** it prints a plan with `action: create` (or `action: refuse` when blocked by static admission/config), lists declared configuration and items unknown until resolution, creates no state dir or lock file, and does not invoke the provider

#### Scenario: Static plan on a healthy sandbox reports reuse or recreate
- **WHEN** `devcroft up --plan` runs against a healthy sandbox without `--recreate`
- **THEN** it reports `action: reuse_healthy` and exits 0; with `--recreate`, it reports `action: recreate` (without stopping the keeper or requiring `--yes`)

#### Scenario: Static plan does not execute broker commands or mark candidate agent brokers verified
- **WHEN** user configuration defines a command-backed broker or an agent recipe is selected
- **THEN** `devcroft up --plan` does not execute the broker command and marks command-backed and candidate agent brokers as unverified in static plan mode

#### Scenario: Static plan surfaces static refusals with error-contract exit code
- **WHEN** `devcroft up --plan` encounters a static config or admission refusal (such as an untrusted checkout with an evaluator provider, a baseline-denied project root, or a missing env-backed credential)
- **THEN** it reports `action: refuse` naming the layer and reason, exits with the matching error-contract code (2 for `config`, 4 for `backend`), and makes no writes

### Requirement: status --json versioned DTO
The system SHALL provide `devcroft status --json [name | --sandbox <name>]`,
emitting exactly one JSON document on stdout conforming to `schema_version = 1`
with distinct `desired`, `recorded`, and `observed` objects, stable status
codes, and explicit `unknown` distinct from absence. Both text `status` and
`status --json` SHALL render from the same underlying view. The serialized JSON
SHALL NEVER include internal `Meta` secrets such as `proxy_token`.

#### Scenario: Single valid JSON document without secrets
- **WHEN** `devcroft status --json` runs on a sandbox whose `Meta` contains a `proxy_token`
- **THEN** stdout contains exactly one valid JSON document with `schema_version: 1`, `desired`, `recorded`, and `observed`, and neither `proxy_token` nor its value appears anywhere in stdout

#### Scenario: Explicit name status works when project moved or manifest is invalid
- **WHEN** `devcroft status <name>` or `devcroft status --json <name>` runs for a sandbox with recorded state whose project root was moved or whose `devcroft.toml` is invalid
- **THEN** the command succeeds (exit 0), reports `recorded` and `observed` state, and reports `desired.state` as `"missing"` or `"invalid"` rather than failing or backfilling unobserved fields

#### Scenario: Legacy Meta without provider does not backfill recorded.provider from desired
- **WHEN** `devcroft status --json` reads a legacy `meta.json` that has no `provider` field
- **THEN** `recorded.provider` is `null` rather than copied from `desired.provider`

### Requirement: logs --service filtered snapshot
The system SHALL provide `devcroft logs [name] [--tail N] [--service <service>]`
to return a bounded-memory snapshot of lines verified to be attributed to
`<service>` from the sandbox's service log.

#### Scenario: Unknown service is refused at layer config
- **WHEN** `devcroft logs --service nonexistent` runs on a sandbox whose recorded `declared_services` does not contain `nonexistent`
- **THEN** it fails with exit code 2 naming layer `config` and the declared services

#### Scenario: Verified attribution excludes substring false positives
- **WHEN** `services.log` contains lines from `api` mentioning `postgres` in the message body alongside lines attributed to `postgres`
- **THEN** `devcroft logs --service postgres` outputs only lines attributed to `postgres` and excludes `api`'s lines

#### Scenario: Piped output stays raw while TTY output escapes terminal controls
- **WHEN** `devcroft logs --service db` runs piped versus on a TTY
- **THEN** piped output preserves raw bytes and TTY output escapes C0/C1 control sequences

### Requirement: Tunnel hint uses valid OpenSSH syntax
When `up` explains how to reach a port inside a sandbox's private network
namespace (both in the startup note and in the `network.services.<name>.expose`
refusal), it SHALL suggest `ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft`
and SHALL NOT suggest `devcroft ssh -L`.

#### Scenario: Private-namespace port hint names OpenSSH directly
- **WHEN** `up` emits the network-namespace port note or refuses `network.services.<name>.expose`
- **THEN** the message contains `ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft` and does not contain `devcroft ssh -L`
