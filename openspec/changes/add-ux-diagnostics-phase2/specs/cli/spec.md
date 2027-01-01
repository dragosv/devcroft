## ADDED Requirements

### Requirement: ssh-config --diff pure preview and strict validation
The system SHALL provide `devcroft ssh-config --diff`, which previews the exact
changes `devcroft ssh-config --write` would make to `~/.ssh/config` without
generating client SSH keys or creating/modifying any files. Both
`ssh-config --diff` and `ssh-config --write` SHALL refuse an unreadable
`~/.ssh/config` (exit 1) or one with ambiguous/malformed devcroft markers
(exit 2) rather than treating it as empty.

#### Scenario: Preview generates no keys and matches --write byte-for-byte
- **WHEN** `devcroft ssh-config --diff` runs with no existing client keypair and no `~/.ssh/config`
- **THEN** it exits 0, prints the unified diff of the managed block to stdout, creates neither the keypair nor `~/.ssh/config`, and running `devcroft ssh-config --write` afterwards produces the exact target content previewed

#### Scenario: Unreadable or ambiguous ~/.ssh/config is refused
- **WHEN** `~/.ssh/config` has an unmatched begin marker, duplicate managed blocks, or is unreadable
- **THEN** both `devcroft ssh-config --diff` and `devcroft ssh-config --write` fail explicitly (exit 2 for ambiguous markers, exit 1 for unreadable) and leave `~/.ssh/config` untouched

### Requirement: status --next target-valid recommendations
The system SHALL provide `devcroft status --next` (usable alone or alongside
`--json`) that emits ordered next-step recommendations derived strictly from
`StatusView`. Every recommended command SHALL be an existing `devcroft` command
valid for the selected sandbox and generation, labeled with its safety class
(`read_only`, `non_destructive`, or `destructive_validate_first`). An
unvalidated `--recreate` SHALL NOT be presented as a safe action; `--plan`
preflight SHALL precede any recreate recommendation.

#### Scenario: Stale sandbox recommends preflight plan before recreate
- **WHEN** `devcroft status --next` or `devcroft status --json --next` runs on a healthy sandbox with drifted provider/env/manifest state
- **THEN** it recommends `devcroft up --plan <name> --recreate` (`read_only`) ahead of `devcroft up <name> --recreate` (`destructive_validate_first`)

#### Scenario: Failed service recommends logs --service
- **WHEN** a sandbox has a failed or unreachable service
- **THEN** `devcroft status --next` recommends `devcroft logs <name> --service <svc>` (or `devcroft logs <name>` when the supervisor is unreachable)

#### Scenario: Missing or invalid manifest does not recommend up
- **WHEN** `devcroft status <name> --next` runs on a sandbox whose manifest is missing or invalid
- **THEN** it does not recommend `devcroft up` or `devcroft up --recreate`

### Requirement: why --env --recorded explains recorded origins without values
The system SHALL provide `devcroft why --env <NAME> --recorded [name]`, which
reports the recorded generation's status and origin for `<NAME>` (credentials,
brokers, port allocations, stripped runtime env, agent launch env,
`not_applied`, or session locale) and SHALL NEVER print secret or literal
variable values.

#### Scenario: Recorded broker and credential variables report origin without values
- **WHEN** `devcroft why --env <NAME> --recorded` queries a recorded credential or broker variable
- **THEN** stdout names the recorded origin (`[credentials] env` or `[[credentials.broker]]` and host) and does not print any variable value

### Requirement: why --exec explains calculated executable provenance
The system SHALL provide `devcroft why --exec <CMD> [name]`, which reports
calculated provenance for known utilities from recorded `base_runtime` entries
(and compiled policy for absolute paths) and SHALL state explicitly that actual
exec success also depends on cwd, per-session `PATH`, and overlays.

#### Scenario: Known base utility reports recorded provenance with caveat
- **WHEN** `devcroft why --exec sh` runs against a sandbox with recorded `base_runtime`
- **THEN** it prints the recorded provenance (`closure`, `provider`, `runtime`, `host`, or `absent`) and notes that actual exec also depends on cwd, per-session `PATH`, and overlays

#### Scenario: Unknown project utility reports UNKNOWN without claiming guaranteed exec
- **WHEN** `devcroft why --exec custom-tool` runs for a name not in recorded `base_runtime`
- **THEN** it prints `UNKNOWN` and explains that provenance is not guaranteed statically

### Requirement: policy --diff compares labeled recorded and desired runtime views
The system SHALL provide `devcroft policy --diff [name]`, which compares the
verified recorded generation's runtime policy against the current manifest's
desired runtime policy (after read-only trust admission), labels both views
explicitly, separates `up`-resolved provider/runtime grants from manifest-owned
differences, and compares `[provisioning.network]` in its own labeled section
rather than mixing runtime and provisioning policies.

#### Scenario: Manifest edit surfaces labeled runtime diff
- **WHEN** a sandbox has a verified recorded policy artifact and `devcroft.toml` adds a new `[network] allow` host
- **THEN** `devcroft policy --diff` prints both labeled headers (`recorded` vs `desired`), shows the added host in the runtime diff, keeps `up`-only grants separated, and does not mix provisioning rules into runtime rules

#### Scenario: Unrecorded sandbox refuses policy --diff cleanly
- **WHEN** `devcroft policy --diff` runs for a sandbox with no verified recorded policy artifact
- **THEN** it exits 2 naming the missing recorded policy rather than diffing desired against desired
