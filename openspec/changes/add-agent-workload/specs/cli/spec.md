# cli Delta Specification (add-agent-workload)

## ADDED Requirements

### Requirement: --name is accepted wherever a sandbox is resolved
The system SHALL accept `--name` on the commands that resolve a sandbox,
selecting the sandbox identity explicitly instead of deriving it from the
discovered manifest. When `--name` is given, the system SHALL NOT require
the discovered manifest's declared name to match it.

#### Scenario: Name override resolves an existing sandbox
- **WHEN** `exec --name feature-a` runs from a worktree whose manifest
  declares a different name
- **THEN** the command targets `feature-a`, without the
  manifest-mismatch error that an unqualified name argument produces

#### Scenario: Fan-out across worktrees is scriptable
- **WHEN** several worktrees each run `up --name <distinct>`
- **THEN** each produces its own sandbox, with no committed file edited
  in any of them

### Requirement: Credential exposure is disclosed at up
The system SHALL print exactly one line per exposed credential at `up`,
naming the credential and the shape it was delivered in. The disclosure
SHALL appear whether or not the sandbox was already running, and SHALL
NOT be suppressed by the sandbox being idempotently up.

#### Scenario: Disclosure on a repeat up
- **WHEN** `up` runs against an already-running sandbox that exposes a
  credential
- **THEN** the disclosure line is still printed, so exposure is never
  invisible on a subsequent run

### Requirement: up accepts a tooling layer per invocation
The system SHALL accept `--tools <path>` on `up`, naming a tooling layer
for that invocation in place of the one in the user's configuration. It
SHALL be a flag, not a new command.

**Superseded by `remove-tooling-layer` (2026-12-04), once implemented.** `up` has no `--tools`
and refuses unknown flags.

#### Scenario: Per-invocation layer
- **WHEN** `up --tools ~/agents` runs with no user configuration file
- **THEN** the sandbox comes up with that layer, and `status` names it

### Requirement: up and status name the tooling layer
The system SHALL print, at `up`, one line naming the tooling layer in
use, and SHALL show it in `status` together with the layer's binaries
that the project's `PATH` shadows. Neither SHALL print anything about a
tooling layer when none is in use.

**Superseded by `remove-tooling-layer` (2026-12-04), once implemented.** `status` names a
legacy layer without resolving it, and a new generation has none.

#### Scenario: Layer named at up
- **WHEN** `up` brings up a sandbox with a tooling layer
- **THEN** it prints one line naming the layer's path and provider

#### Scenario: No layer, no line
- **WHEN** `up` runs with no tooling layer
- **THEN** its output is unchanged from before this capability

### Requirement: doctor reports tooling layer resolvability
The system SHALL report through `doctor` whether a configured tooling
layer can be resolved on this host, distinguishing "no tooling layer
configured" from "configured but not resolvable" and naming the fix in
the latter case.

**Superseded by `remove-tooling-layer` (2026-12-04), once implemented.** `doctor` reports a
legacy `[tools]` as one `FAIL` line and resolves nothing.

#### Scenario: Tooling layer configured but unresolvable
- **WHEN** `doctor` runs where the configured tooling layer's provider
  is unavailable
- **THEN** it reports the failure and names the fix, rather than leaving
  it to surface as an `up` failure later

#### Scenario: No tooling layer configured
- **WHEN** `doctor` runs with no tooling layer in the user's
  configuration
- **THEN** it reports that none is configured, and does not treat the
  absence as a problem

### Requirement: Project-root conflict is actionable
The system SHALL report a project-root conflict as an error naming both
roots, the sandbox name involved, and `--name` as the resolution, at
layer `keeper` or `config` consistent with the error contract, never as a
generic failure.

#### Scenario: Conflict names the fix
- **WHEN** `up` runs from a second worktree under a name already bound to
  another project root
- **THEN** the error names both project roots and instructs the user to
  pass `--name`, with a stable exit code

### Requirement: init --agent writes the denial hook
`init` SHALL accept `--agent <agent>`, which writes that agent's denial
hook into the project for the user to commit, registering it in the
agent's own project settings by merging into them, every existing key
kept. A settings file it cannot parse SHALL be refused and left
unchanged, and an agent with no hook wired SHALL be refused as not yet
supported. Nothing SHALL write the hook at `up`.

#### Scenario: The user's settings survive
- **WHEN** the project already has agent settings
- **THEN** `init --agent` adds the hook once, keeps every other key, and
  refuses a file that is not valid JSON without touching it

#### Scenario: An unwired agent is refused
- **WHEN** `init --agent` names an agent no hook is wired for
- **THEN** it fails at layer `config`, saying the agent is not yet
  supported, and writes nothing

### Requirement: The denial hook speaks only for the policy
The hook SHALL add context to a failed tool call only when the sandbox's
compiled policy refuses a path or host that the failure names, deciding by
the policy rather than by the error text, and SHALL stay silent for every
other failure and outside any sandbox.

#### Scenario: A path the sandbox hides is explained
- **WHEN** a tool call inside the sandbox fails on a path no rule grants,
  with the same "no such file or directory" a missing file gives
- **THEN** the hook names the path as not granted, and states what the
  sandbox grants and that the user changes it with `up --recreate`

#### Scenario: A genuinely missing file is not
- **WHEN** a tool call fails on a path inside the grants that does not
  exist, or fails for any reason the policy did not cause
- **THEN** the hook adds nothing
