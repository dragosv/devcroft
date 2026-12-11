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

### Requirement: brew's hosts are allowed with their own origin
In a sandbox with a brew prefix, unless the manifest sets
`[network] brew = false`, the compiled policy SHALL add exactly brew's
pinned host list to the domain allowlist, each host with origin
`brew:network`. It SHALL add no wildcard and no other host. `policy --render`
SHALL list each host with that origin. `why --host` for one of them SHALL
name `brew:network`, unless the manifest also allows that host, in which case
it SHALL name both origins. Without a prefix, or with `brew = false`, the
policy SHALL contain no `brew:network` rule.

#### Scenario: Deny-default project with a prefix
- **WHEN** the manifest has `network.default = "deny"` and the sandbox has a
  prefix
- **THEN** `policy --render` lists `formulae.brew.sh` and `ghcr.io` with origin
  `brew:network`
- **AND** a session's request to a host on neither list is still refused

#### Scenario: Explained by why
- **WHEN** the user runs `devcroft why --host ghcr.io` in that sandbox
- **THEN** the answer is "allowed" with origin `brew:network`

#### Scenario: Opted out
- **WHEN** the manifest sets `[network] brew = false`
- **THEN** `policy --render` contains no `brew:network` rule
- **AND** a session's request to `ghcr.io` is refused, unless the manifest
  allows it itself
