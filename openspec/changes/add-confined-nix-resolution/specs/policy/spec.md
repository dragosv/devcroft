## ADDED Requirements

### Requirement: The resolution context is inspectable
For a provider whose resolution is confined, `policy --render` SHALL show the
resolution context after the provisioning context. It SHALL list every
filesystem grant, the daemon socket and every allowed host, each with its
origin: `provider:<name>` for the provider's binary and closure,
`resolution:<provider>` for hosts from the lock, and
`resolution:<provider>:measured` for the provider's measured hosts. The
resolution line SHALL say the resolution is confined. Nothing SHALL reach the
resolution backend policy that this rendering doesn't show. For a provider
still resolved host-side, the rendering SHALL keep saying so.

#### Scenario: devenv project
- **WHEN** `policy --render` runs for a devenv sandbox after `up`
- **THEN** it shows a resolution context with the daemon socket, the store read-only, the hosts from `devenv.lock` with origin `resolution:devenv`, and no grant of the caller's home

#### Scenario: Provider still host-side
- **WHEN** `policy --render` runs for a provider the measurement gate didn't qualify
- **THEN** its resolution line still says it runs host-side, before any boundary exists
