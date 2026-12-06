## ADDED Requirements

### Requirement: New policies carry no tools origin, legacy ones still render
A policy compiled for a new generation SHALL contain no rule with an origin
that starts with `tools:`. `policy --render` and `why` SHALL still read and
show `tools:<provider>` rules for a legacy generation, from its recorded policy
artifact or, when they rebuild the policy, from its `Meta`.

This requirement supersedes `add-agent-workload`'s "Tooling does not widen the
policy" and "Tooling is visible in introspection" requirements.

#### Scenario: New generation
- **WHEN** the user runs `policy --render` for a sandbox brought up by this
  release
- **THEN** no rule has an origin that starts with `tools:`

#### Scenario: Legacy generation
- **WHEN** a mise sandbox started by the previous release with a tooling layer
  is still running
- **AND** the user runs `policy --render` and `why --path <a path under the
  layer's store root> --op read`
- **THEN** the render shows that store root with origin `tools:<provider>`, and
  `why` answers `ALLOWED` with the same origin

#### Scenario: Legacy generation on a closure-tier project
- **WHEN** the running legacy sandbox is a nix project, whose provider grants
  the same store root as the layer
- **THEN** the render shows the store root twice, once with origin
  `provider:nix` and once with origin `tools:<provider>`
- **AND** `why` answers `ALLOWED` with the first matching rule's origin,
  `provider:nix`
