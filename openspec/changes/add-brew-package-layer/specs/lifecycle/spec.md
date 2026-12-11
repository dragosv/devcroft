## ADDED Requirements

### Requirement: The brew prefix follows the sandbox's lifecycle
`up` SHALL create the sandbox's prefix or reuse it. `down` followed by `up`
SHALL keep the prefix and its installed formulae. `up --recreate` SHALL empty
the prefix after the old generation's keeper has stopped and before the new
keeper starts. `rm` SHALL delete the prefix. Neither SHALL touch another
sandbox's prefix.

#### Scenario: Down and up keep installed tools
- **WHEN** a formula is installed and the user runs `devcroft down` and then
  `devcroft up`
- **THEN** the formula still runs in a new session

#### Scenario: Recreate starts empty
- **WHEN** a formula is installed and the user runs `devcroft up --recreate`
- **THEN** `brew list` in the new generation is empty

#### Scenario: rm deletes only this sandbox's prefix
- **WHEN** two sandboxes have prefixes and the user runs `devcroft rm` on one
- **THEN** that sandbox's prefix no longer exists
- **AND** the other sandbox's prefix and formulae are unchanged

### Requirement: The prefix's place in PATH
In a sandbox with a prefix, a new generation's `PATH` SHALL be: the project's
entries, then the prefix's `bin` and `sbin`, then the POSIX shell's
directory, then devcroft's runtime directory. If the project environment
provides its own `brew`, `up` SHALL print exactly one warning, and the
runtime's `brew` SHALL stay reachable at its runtime path.

#### Scenario: Project entries come first
- **WHEN** the project environment and the prefix both provide `jq`
- **THEN** `command -v jq` in a session resolves to the project's `jq`

#### Scenario: An install appears in a running session
- **WHEN** a session is open and another session installs a formula
- **THEN** the first session can run the formula's executable without
  restarting
