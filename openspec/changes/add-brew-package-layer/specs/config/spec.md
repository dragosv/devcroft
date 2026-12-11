## ADDED Requirements

### Requirement: The manifest can turn brew's network off
The `[network]` table SHALL accept the key `brew`, a boolean that defaults to
`true`. Any other type SHALL fail validation at layer `config`, with exit 2,
naming the key. The key SHALL only remove brew's default hosts. It SHALL
never add a host, and it SHALL be valid whether or not the host has a brew
prefix.

#### Scenario: Default
- **WHEN** the manifest's `[network]` table has no `brew` key
- **THEN** validation succeeds and brew's hosts are allowed in a sandbox with
  a prefix

#### Scenario: Opt-out
- **WHEN** the manifest sets `brew = false` under `[network]`
- **THEN** validation succeeds and no `brew:network` rule is compiled

#### Scenario: Wrong type
- **WHEN** the manifest sets `brew = "no"` under `[network]`
- **THEN** validation fails with exit 2 and names `network.brew`
