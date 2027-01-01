## ADDED Requirements

### Requirement: Atomic managed ssh-config writes
`write_managed_section` SHALL validate existing content and markers before
writing, SHALL reject unreadable or ambiguous files, and SHALL write updates
atomically via temp-file + sync + rename so `~/.ssh/config` is never left
partially written.

#### Scenario: Atomic update preserves outside content
- **WHEN** `write_managed_section` updates an existing `~/.ssh/config` containing user host entries
- **THEN** the user entries outside the markers remain byte-for-byte intact and no temporary file is left behind
