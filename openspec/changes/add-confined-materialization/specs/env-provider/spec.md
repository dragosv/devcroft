## ADDED Requirements

### Requirement: mise admits every backend through confined materialization
The mise provider SHALL admit every mise backend: core, `aqua:`, `github:`,
`ubi:`, `conda:`, `cargo:`, `npm:`, `pipx:`, `pypi:`, `go:`, `gem:`, `spm:`,
`asdf:` and `vfox:` plugins, and bare registry names resolved by the lock. It
SHALL install them only through confined materialization. It SHALL still
require a lock entry for every selected tool, and the manifest's and lock's
bytes SHALL be unchanged after `up`.

#### Scenario: Core runtime
- **WHEN** `mise.toml` declares `node = "24"` and the lock pins it
- **THEN** `up` materializes it confined and `exec -- node --version` prints the locked version

#### Scenario: Tool without a lock entry
- **WHEN** a selected tool has no lock entry for this platform
- **THEN** `up` fails at layer `provider`, exit code 3, naming the tool and `mise lock`

### Requirement: pixi admits every dependency kind through confined materialization
The pixi provider SHALL admit Conda packages, PyPI wheels and source
distributions, and editable, path and VCS dependencies, including the
project's own editable install. Conda post-link scripts SHALL also be
admitted. It SHALL install them only through confined materialization, with
strict lock checking, and the manifest's and lock's bytes SHALL be unchanged.

#### Scenario: Default pyproject layout
- **WHEN** a `pixi init --format pyproject` project with a PyPI dependency is brought up
- **THEN** `up` succeeds and `exec -- python -c "import <project>"` imports the project from its directory

#### Scenario: Stale lock
- **WHEN** the lock is missing, stale or lacks the selected platform or environment
- **THEN** `up` fails with a corrective hint and no relock or substitute environment

### Requirement: Any HTTPS channel, index or registry
Locked artifact URLs SHALL be accepted on any host when they use `https://`
and carry no credentials or fragment. A URL with `http://`, embedded
credentials or a fragment SHALL be refused, naming it.

#### Scenario: Mirror channel
- **WHEN** a pixi lock names packages on a public mirror other than `conda.anaconda.org` and `repo.prefix.dev`
- **THEN** `up` materializes them, and that host appears in the materialization policy

### Requirement: Pin level is reported per tool
Each admitted backend SHALL be classified, as measured for the qualified
installer version, as `bytes` when its lock pins every installed artifact by
checksum, or as `version` when it pins only the tool's version. A `bytes`
tool SHALL carry the artifact-tier guarantee. When any `version` tool is
selected, `up` SHALL print exactly one warning naming each such tool, the
reason and the fallback, and `status` SHALL show the pin level per tool.

#### Scenario: npm tool
- **WHEN** a mise project declares an `npm:` tool classified `version`
- **THEN** `up` prints one warning naming it and that its dependencies are not pinned by the lock, and `status` shows `pin: version` for it

#### Scenario: Only byte-pinned tools
- **WHEN** every selected tool is classified `bytes`
- **THEN** `up` prints no pin warning

### Requirement: Hosts are admitted by qualification row
mise and pixi SHALL be admitted on a host target only when that target has a
qualification row in which a real project materializes confined, a build
passes in the sandbox, and a sentinel shows that nothing ran on the host.
Native ARM64 macOS and glibc Linux are qualified. x64 macOS, x64 glibc Linux
and musl Linux SHALL be refused, naming the target, until their rows pass.

#### Scenario: Unqualified target
- **WHEN** `up` runs a mise or pixi project on a target without a qualification row
- **THEN** it fails at layer `provider`, exit code 3, naming the target, before materialization
