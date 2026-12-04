## ADDED Requirements

### Requirement: Reports describe the full support scope
`up`, `status` and `doctor` SHALL describe mise and pixi without the removed
profile limits. `doctor` SHALL report the shell a mise or pixi sandbox would
use, which is the environment's or devcroft's runtime shell, never the host's
`/bin/sh`. It SHALL also name an unqualified host target. `doctor` SHALL state
that `mise run` and `pixi run` are not available inside a sandbox.

#### Scenario: doctor on a mise project
- **WHEN** `devcroft doctor` runs in a mise project on a qualified target
- **THEN** it reports the runtime or environment shell, makes no claim that only `http:` tools are supported, and says tasks are not available inside
