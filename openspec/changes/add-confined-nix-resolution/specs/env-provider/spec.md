## ADDED Requirements

### Requirement: devenv and nix resolve confined
The devenv provider (`devenv build shell`, `devenv eval`) and the nix
provider (`nix flake metadata`, `nix eval`, `nix print-dev-env --json`) SHALL
run their resolution through confined resolution. The captured environment,
grants and staleness behaviour SHALL be unchanged. Each SHALL still fail at
layer `provider` when its environment, lock or development shell is missing.

#### Scenario: nix flake
- **WHEN** a locked flake with a `devShells.<system>.default` is brought up
- **THEN** `up` resolves it confined, and `exec` runs with the same environment as before this change

### Requirement: flox and devbox resolve confined only when qualified
The flox and devbox providers SHALL resolve confined if, and only if, the
measurement gate records that their resolution works confined on macOS ARM64
and Linux ARM64. Until then they SHALL resolve host-side, and
`policy --render` and `up` SHALL say so as they do today.

#### Scenario: Unqualified provider
- **WHEN** the gate records that devbox's resolution doesn't work confined
- **THEN** devbox resolves host-side, and `policy --render` says its resolution runs before any boundary exists
