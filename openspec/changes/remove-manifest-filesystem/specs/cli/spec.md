## ADDED Requirements

### Requirement: init writes no filesystem section
`devcroft init` SHALL write a manifest that contains no `[filesystem]` table,
commented or not.

#### Scenario: A new manifest
- **WHEN** the user runs `devcroft init` in a directory without a manifest
- **THEN** the written `devcroft.toml` doesn't contain the string
  `[filesystem]`
- **AND** `devcroft up` accepts it without editing

### Requirement: No message suggests the removed section
No output of devcroft SHALL suggest `[filesystem]`, `filesystem.allow`,
`filesystem.read` or `filesystem.deny` as a remedy. That includes warnings at
`up`, provisioning-hook failures, the trust-store fallback and the policy
description that the agent hook gives a coding agent. The removal message
itself (config spec) is the only output that names the section, and it names
it as removed.

#### Scenario: First up on macOS
- **WHEN** a non-native sandbox is brought up on macOS for the first time
- **THEN** the note about private temp says the host's `/tmp` isn't shared and
  doesn't mention `[filesystem]`

#### Scenario: An agent hits a denial
- **WHEN** the agent hook reports a denied tool call to Claude Code
- **THEN** its description of the policy names no `[filesystem]` key

### Requirement: A generation that carries removed rules is named
When a sandbox's running generation was compiled with a rule whose origin
starts with `manifest:filesystem`, `devcroft status` and a plain `devcroft up`
on that healthy sandbox SHALL each print exactly one line. The line SHALL say
that the running generation still carries rules from the removed
`[filesystem]` section and that `devcroft up --recreate` applies the current
manifest. Both commands SHALL read this from the generation's recorded policy
artifact, not from the current manifest. `policy --render` SHALL keep showing
those rules with their recorded origins until a new generation starts, and
`why` SHALL answer from them.

A running generation's artifact can't be verified when the sandbox's record
names no policy digest, or names one that the artifact is missing for or
doesn't match. Then `policy --render` SHALL report its rebuilt policy as
incomplete, naming the artifact, and SHALL NOT report it as complete. `why`
SHALL print `UNKNOWN` with the same reason and exit 1, never `ALLOWED` or
`DENIED`. `status` and a plain `up` on that healthy sandbox SHALL each print
exactly one line saying that they can't confirm whether the running
generation still carries rules from the removed section, naming the artifact
and `devcroft up --recreate`.

#### Scenario: Manifest migrated, sandbox still running
- **WHEN** a sandbox started with `[filesystem] read = ["/opt/data"]` is still
  running
- **AND** the user removes the table from the manifest and runs
  `devcroft status`
- **THEN** `status` prints the line naming `devcroft up --recreate`
- **AND** `policy --render` shows `/opt/data` with origin
  `manifest:filesystem.read`, read from the recorded artifact

#### Scenario: Plain up on the running legacy generation
- **WHEN** the same user runs `devcroft up` without `--recreate`
- **THEN** `up` reports the sandbox as already up and prints the same line
  once

#### Scenario: Artifact lost while the sandbox runs
- **WHEN** the same sandbox is still running and its recorded policy artifact
  is deleted on the host
- **AND** the user runs `devcroft policy --render`
- **THEN** the render says it's incomplete and names the missing artifact
- **AND** `devcroft why --path /opt/data --op read` prints `UNKNOWN`, names the
  missing artifact and exits 1
- **AND** `devcroft status` prints one line saying it can't confirm the
  migration, naming the artifact and `devcroft up --recreate`

#### Scenario: Recreated
- **WHEN** the user runs `devcroft up --recreate`
- **THEN** the new generation has no rule whose origin starts with
  `manifest:filesystem`, and `status` prints no such line
