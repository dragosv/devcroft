## ADDED Requirements

### Requirement: Locale tables grant on macOS
On macOS the compiled policy of every sandbox SHALL grant `/usr/share/locale`
read-only with origin `env:locale`, shown by `policy --render` and attributed
by `why`. The grant SHALL NOT be writable, SHALL NOT extend to any other
directory under `/usr/share`, and SHALL replace the `brew:system-data`
origin. On Linux the system SHALL add no grant for the session locale.

#### Scenario: Read permitted, write denied
- **WHEN** on macOS a session reads `/usr/share/locale/C.UTF-8/LC_CTYPE` and then creates a file in `/usr/share/locale`
- **THEN** the read succeeds, the write is denied, and `devcroft why` attributes the read to `env:locale`

#### Scenario: Sibling data stays denied
- **WHEN** on macOS a session lists `/usr/share/i18n`
- **THEN** the operation is denied

#### Scenario: No brew-specific origin
- **WHEN** `policy --render` runs for a macOS sandbox with a brew prefix
- **THEN** `/usr/share/locale` appears once, with origin `env:locale`, and no rule carries `brew:system-data`
