## ADDED Requirements

### Requirement: A new generation composes only the project's environment and devcroft's runtime
A new generation's `PATH` SHALL be the project environment's reachable
entries, then the POSIX shell's directory, then devcroft's runtime directory.
In a sandbox with a brew prefix (`add-brew-package-layer`), the prefix's `bin`
and `sbin` SHALL come after the project's entries and before the POSIX shell's
directory. No entry SHALL come from the user configuration. A selected agent
package SHALL add no entry. A host executable SHALL stay refused, including at
a path a tooling layer used to make reachable.

This requirement supersedes `add-agent-workload`'s "Tooling contributes PATH
entries only, after the project's" and "A changed tooling layer is stale, not
silently applied" requirements.

#### Scenario: PATH of a new generation
- **WHEN** a sandbox without a brew prefix is brought up by this release
- **THEN** `PATH` inside it lists the project's entries, then the POSIX shell's
  directory, then the runtime directory, and nothing else

#### Scenario: PATH of a new generation with a brew prefix
- **WHEN** a sandbox with a brew prefix is brought up
- **THEN** `PATH` inside it lists the project's entries, then the prefix's
  `bin` and `sbin`, then the POSIX shell's directory, then the runtime
  directory, and nothing else

#### Scenario: A host binary stays refused
- **WHEN** a session executes a host binary by absolute path, such as one under
  a former tooling layer's directory outside every grant
- **THEN** the kernel refuses it, on Linux and on macOS

### Requirement: A running legacy generation is left alone until recreated
A generation that started with a tooling layer SHALL keep its `PATH` and policy
until it's recreated. devcroft SHALL NOT restart, modify or reconfigure its
keeper. `devcroft up --recreate` SHALL replace it with a generation that has no
tooling layer, once the user configuration no longer contains `[tools]`.

#### Scenario: Sessions keep the layer
- **WHEN** a legacy generation is running and the user opens a new session in it
- **THEN** the session's `PATH` still includes the layer's entries

#### Scenario: Recreated without the layer
- **WHEN** the user removes `[tools]` and runs `devcroft up --recreate`
- **THEN** the new generation's `PATH` and policy contain nothing from the layer
- **AND** a selected agent package is the one recorded before recreation
