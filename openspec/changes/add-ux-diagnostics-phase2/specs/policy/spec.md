## ADDED Requirements

### Requirement: Structured labeled policy diff
`policy::diff_labeled` SHALL compare a recorded `CompiledPolicy` against a
desired `CompiledPolicy` with explicit view labels, separating `up`-resolved
grant origins from manifest-owned rules and comparing provisioning allowlists
in a separate labeled section.

#### Scenario: Identical manifest rules with up-only grants report no manifest drift
- **WHEN** recorded policy differs from desired policy only by `up`-resolved grants (`provider:*`, `runtime:*`, `ca-bundle`)
- **THEN** the manifest runtime diff reports no changes and lists the `up`-resolved grants in their own labeled section
