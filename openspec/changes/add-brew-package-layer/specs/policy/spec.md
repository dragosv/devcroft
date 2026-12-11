## ADDED Requirements

### Requirement: The brew prefix is a read-write grant with its own origin
When a sandbox has a brew prefix, the compiled policy SHALL grant exactly that
directory read-write, with exec allowed, and with origin `brew:prefix`. The
grant SHALL appear in `policy --render` and in `why --path` for any path
inside the prefix. No other sandbox's prefix and no part of the parent
directory SHALL be granted. A manifest SHALL NOT be able to add or change
this grant.

#### Scenario: Rendered grant
- **WHEN** a sandbox with a prefix is up and the user runs
  `devcroft policy --render`
- **THEN** the output lists the prefix with origin `brew:prefix`

#### Scenario: Another sandbox's prefix is denied
- **WHEN** a session in sandbox B executes, lists or writes a path inside
  sandbox A's prefix
- **THEN** the kernel refuses each operation
- **AND** writing inside B's own prefix succeeds

#### Scenario: The parent directory is not granted
- **WHEN** a session lists the parent directory of its prefix
- **THEN** the kernel refuses it

### Requirement: The prefix is refused when its ownership is not certain
`up` SHALL fail at layer `config`, naming the path, when the prefix directory
or its parent is a symlink, is not owned by the current user, or is writable
by group or others. It SHALL also fail when the prefix belongs to another
sandbox, or is not empty and names no owner. When the parent directory is
absent, `up` SHALL print exactly one warning that names the aspect, the
reason and the fallback, and SHALL grant nothing.

#### Scenario: A symlinked prefix
- **WHEN** the prefix path is a symlink and the user runs `devcroft up`
- **THEN** `up` exits 2 and names the path

#### Scenario: No parent directory
- **WHEN** the parent directory does not exist and the user runs `devcroft up`
- **THEN** `up` succeeds with one warning naming the brew prefix
- **AND** `policy --render` shows no `brew:prefix` grant
