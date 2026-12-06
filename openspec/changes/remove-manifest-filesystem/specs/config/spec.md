## ADDED Requirements

### Requirement: The manifest names no host path to grant
The manifest schema SHALL NOT contain a `[filesystem]` section. No key in
`devcroft.toml` SHALL name a host path that the compiled policy grants. A
manifest with only `[sandbox] name` SHALL compile to a policy that grants the
project root read-write with origin `workspace` and has no rule with origin
`manifest:filesystem.allow`, `manifest:filesystem.read` or
`manifest:filesystem.deny`.

This requirement supersedes the `[filesystem]` part of `add-mvp-core`'s
"Manifest schema" requirement and its "Filesystem policy validation"
requirement.

#### Scenario: Minimal manifest
- **WHEN** the manifest contains only `[sandbox] name = "myproj"`
- **THEN** validation succeeds, and `policy --render` shows the project root
  read-write with origin `workspace`
- **AND** no rule in the render has an origin that starts with
  `manifest:filesystem`

#### Scenario: Removed keys are not offered as suggestions
- **WHEN** the manifest contains a misspelled table such as `[filesytem]`
- **THEN** it fails as an unknown key at layer `config` with exit code 2
- **AND** the suggestion never names `filesystem` or any of its former keys

### Requirement: A legacy filesystem table is refused, never ignored
A manifest that contains a `[filesystem]` table in any form SHALL be refused
at layer `config` with exit code 2, before any provider runs and before any
state is created or changed. That includes an empty table, `allow = ["."]`
alone and a table with only `deny`. The message SHALL say that `[filesystem]`
was removed, that the workspace is granted without it, and that data from
outside the workspace must come in as a versioned input, meaning an immutable
commit or a content digest. It SHALL NOT name any flag, configuration key or
command that grants a host path.

#### Scenario: Empty table
- **WHEN** the manifest contains `[filesystem]` with no keys and the user runs
  `devcroft up`
- **THEN** `up` exits with code 2 at layer `config` with the removal message
- **AND** no state directory is created and the provider isn't invoked

#### Scenario: Deny-only table
- **WHEN** the manifest contains `[filesystem] deny = ["secrets"]`
- **THEN** it's refused with the same message, not accepted with the deny
  dropped

#### Scenario: The former default written out
- **WHEN** the manifest contains `[filesystem] allow = ["."]`
- **THEN** it's refused with the same message

#### Scenario: Message offers no passthrough
- **WHEN** any manifest with a `[filesystem]` table is refused
- **THEN** the message names an immutable commit or a content digest as the
  way to bring in outside data
- **AND** it doesn't mention `[filesystem]` keys as something to change, a
  user-configuration key, a flag or `devcroft trust` as a way to grant a path

### Requirement: Implicit name resolution reads only the sandbox name
When a command resolves its sandbox from the manifest found in the current
directory or its ancestors, and needs only the name, it SHALL read
`[sandbox].name` and validate it as a slug. It SHALL NOT validate the rest of
the manifest. This applies to `down`, `rm` and `logs`, to every `fleet`
subcommand other than `fleet up`, and to how `exec`, `shell`, `ssh` and `proxy`
find the sandbox to attach to. A command that builds or inspects a generation
SHALL still parse and validate the whole manifest. That covers `up`, `status`,
`policy --render`, `why`, `doctor`, `fleet up`, and the automatic start in
`exec`, `shell`, `ssh` and `proxy`.

#### Scenario: Teardown with a legacy manifest
- **WHEN** a sandbox is running and its manifest still contains `[filesystem]`
- **AND** the user runs `devcroft down` from the project with no name
- **THEN** the sandbox stops and the command exits 0
- **AND** `devcroft rm --yes` and `devcroft logs` succeed the same way, with
  and without an explicit name

#### Scenario: Fleet teardown with a legacy manifest
- **WHEN** a fleet started before the migration is running and its manifest
  still contains `[filesystem]`
- **AND** the user runs `devcroft fleet ls`, `devcroft fleet stop <id>` and
  `devcroft fleet rm --all --yes` from the project
- **THEN** each command succeeds
- **AND** `devcroft fleet up` fails at layer `config` with the removal message

#### Scenario: Attach to a healthy legacy sandbox
- **WHEN** a sandbox is running and its manifest still contains `[filesystem]`
- **AND** the user runs `devcroft exec -- true`
- **THEN** the command runs in that sandbox, under the policy it started with

#### Scenario: Automatic start with a legacy manifest
- **WHEN** a sandbox is down and its manifest still contains `[filesystem]`
- **AND** the user runs `devcroft shell`
- **THEN** the automatic start fails at layer `config` with exit code 2 and the
  removal message, and no keeper starts
- **AND** `devcroft shell --no-up` fails as it does for any stopped sandbox,
  without parsing the rest of the manifest

#### Scenario: An invalid name is still refused
- **WHEN** the manifest's `[sandbox].name` isn't a valid slug
- **THEN** name resolution fails at layer `config` with exit code 2, as before
