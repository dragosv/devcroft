## ADDED Requirements

### Requirement: up has no tooling flag and refuses unknown flags
`devcroft up` SHALL NOT accept `--tools`, and `--help` SHALL NOT list it. Any
argument to `up` that starts with `-` and isn't one of its flags SHALL fail at
the usage layer with exit code 2, naming the argument, and SHALL NOT be read as
a sandbox name. For `--tools` and `--tools=<dir>`, the message SHALL say that
the tooling layer was removed.

This requirement supersedes `add-agent-workload`'s "up accepts a tooling layer
per invocation" requirement.

#### Scenario: The removed flag with a value
- **WHEN** the user runs `devcroft up --tools /home/me/agents`
- **THEN** `up` exits with code 2, saying the tooling layer was removed, and
  starts nothing

#### Scenario: The removed flag in equals form
- **WHEN** the user runs `devcroft up --tools=/home/me/agents`
- **THEN** `up` exits with code 2 with the same message, and the value isn't
  treated as a sandbox name

#### Scenario: A misspelled flag
- **WHEN** the user runs `devcroft up --recreat`
- **THEN** `up` exits with code 2 naming `--recreat` as an unknown flag, not as
  a sandbox name

#### Scenario: Help
- **WHEN** the user runs `devcroft --help`
- **THEN** the output doesn't contain `--tools`

### Requirement: doctor reports a legacy tooling table without resolving it
`devcroft doctor` SHALL report a user configuration that contains `[tools]` as
one `FAIL` line that names the file, says the tooling layer was removed, and
names the replacements. It SHALL NOT resolve any environment for it. With no
`[tools]`, `doctor` SHALL print no tooling line.

This requirement supersedes `add-agent-workload`'s "doctor reports tooling
layer resolvability" requirement.

#### Scenario: Legacy table
- **WHEN** the user configuration contains `[tools] path = "~/agents"`
- **THEN** `doctor` prints one `FAIL` line with the removal message, and runs
  no provider for `~/agents`

#### Scenario: No table
- **WHEN** the user configuration has no `[tools]`
- **THEN** `doctor`'s output contains no line about a tooling layer

### Requirement: status and up name a legacy layer without resolving it
For a running generation whose `Meta` records a tooling layer, `devcroft
status`, and a plain `devcroft up` that finds that sandbox healthy, SHALL each
print one line that names the recorded path and provider, says it's a legacy
tooling layer, and names `devcroft up --recreate`. Neither SHALL resolve the
layer, compare fingerprints or report staleness for it. For a generation
without one, neither SHALL print a tooling line.

This requirement supersedes `add-agent-workload`'s "up and status name the
tooling layer" requirement.

#### Scenario: Legacy generation
- **WHEN** a sandbox started by the previous release with a tooling layer is
  still running
- **AND** the user runs `devcroft status`, with or without `[tools]` still in
  the user configuration
- **THEN** `status` prints the legacy line, and nothing reading `unknown`

#### Scenario: Plain up on a legacy generation
- **WHEN** the same sandbox is running and the user runs `devcroft up` without
  `--recreate`
- **THEN** `up` reports the sandbox as already up and prints the legacy line
  once

#### Scenario: New generation
- **WHEN** the user runs `devcroft status` for a sandbox brought up by this
  release
- **THEN** the output has no tooling line
