## ADDED Requirements

### Requirement: The materialization context is inspectable
`policy --render` SHALL show the materialization context of an artifact-tier
sandbox after the runtime and provisioning contexts. That covers every
filesystem grant, every allowed host and every brokered host, each with its
origin: `provider:<name>` for the provider binary,
`materialization:<provider>` for hosts from the lock, and
`materialization:<provider>:<backend>` for a backend's measured hosts. Nothing
SHALL reach the materialization backend policy that this rendering doesn't
show.

#### Scenario: Rendered hosts match the lock
- **WHEN** `policy --render` runs for a pixi sandbox
- **THEN** the materialization context lists every host its lock names, with origin `materialization:pixi`, and no other host without an origin
