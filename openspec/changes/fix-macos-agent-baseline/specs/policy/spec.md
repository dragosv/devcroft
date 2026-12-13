## ADDED Requirements

### Requirement: A missing file under /etc reads as missing on macOS
On macOS, every session policy SHALL let a session resolve the `/etc`
symlink, by reading that link's own metadata, and SHALL grant nothing
beneath it. A path under `/etc` that doesn't exist on the host SHALL fail to
open with `ENOENT`, as in the Linux mount view. A file that exists there
SHALL stay unreadable, its attributes SHALL stay unreadable, and a directory
SHALL stay unlistable, unless another rule grants it. The rule SHALL carry
origin `baseline`. `why` SHALL keep answering `DENIED` for a read under
`/etc` that no other rule grants. Linux SHALL be unchanged.

#### Scenario: An optional configuration file that doesn't exist
- **WHEN** a session on macOS opens `/etc/codex/requirements.toml`, and no
  such file exists on the host
- **THEN** the open fails with `ENOENT`, not `EPERM`

#### Scenario: An agent that reads an optional file in /etc
- **WHEN** the Codex of `devenv-codex-sample`, or the Crush of
  `devenv-crush-sample`, runs a prompt in a sandbox on macOS with a dummy key
- **THEN** it reaches its vendor's API and is refused there for the key,
  rather than stopping on its configuration file

#### Scenario: What exists stays denied
- **WHEN** a session on macOS reads `/etc/hosts`, reads its attributes with
  `stat`, or lists `/etc`
- **THEN** the kernel refuses it with `EPERM`
- **AND** `why --path /etc/hosts --op read` answers `DENIED`

#### Scenario: Linux is unchanged
- **WHEN** a sandbox is brought up on Linux
- **THEN** its policy has no metadata-only rule, and a missing file under
  `/etc` fails as the mount view makes it fail

### Requirement: Metadata-only rules are inspectable
Every metadata-only rule a session policy hands to the backend SHALL appear
in `policy --render`, in a `filesystem.metadata` section, with its path and
origin. Each entry SHALL cover the path's own metadata and nothing beneath
it. The recorded policy artifact SHALL carry the same list. An artifact
recorded before this list existed SHALL still read, as a policy with no
metadata-only rule.

#### Scenario: The macOS render
- **WHEN** the user runs `policy --render` on macOS
- **THEN** `/etc` appears under `filesystem.metadata` with origin
  `baseline`, and under no other filesystem section
- **AND** `/private/etc` appears in no filesystem section

#### Scenario: The Linux render
- **WHEN** the user runs `policy --render` on Linux
- **THEN** the `filesystem.metadata` section is empty

#### Scenario: An artifact from the previous release
- **WHEN** `policy --render` reads a policy artifact that has no metadata
  list
- **THEN** it renders the policy with an empty `filesystem.metadata` section,
  and reports the render as complete
