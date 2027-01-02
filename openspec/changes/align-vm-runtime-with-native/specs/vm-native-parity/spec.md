## ADDED Requirements

### Requirement: The guest environment comes from the project's provider

A VM instance SHALL take its environment from the provider and lock that the
project's `devcroft.toml` names, resolved for the guest's Linux target inside a
preparation VM. The guest SHALL NOT use a bundle's fixed workload image as the
project's toolchain. A bundle MAY supply devcroft's own runtime, kernel, init and
the pinned provider tools that preparation runs.

#### Scenario: A flox project starts in VM mode

- **WHEN** `devcroft up --vm` runs for a project whose manifest names `flox`
- **THEN** the guest's `PATH` resolves the packages that project's lock lists for
  `aarch64-linux`
- **AND** no executable from the bundle's workload image precedes them

#### Scenario: The same manifest runs natively and in a VM

- **WHEN** one project is brought up natively and, under another name, in VM mode
- **THEN** both report the same provider, lock identity and package set, differing
  only in the target system

#### Scenario: An artifact-tier project starts in VM mode

- **WHEN** `devcroft up --vm` runs for a project whose manifest names `mise` or
  `pixi`
- **THEN** the guest's tools are the ones that provider's lock pins for
  `linux-aarch64`, installed by the provider inside the preparation VM
- **AND** `up` and `status` show the `artifact` guarantee tier, as they do natively

#### Scenario: Every provider has a VM outcome

- **WHEN** the manifest names any provider devcroft accepts natively (`nix`,
  `flox`, `devbox`, `devenv`, `mise`, `pixi`, `swift`)
- **THEN** `up --vm` either resolves it for the guest or refuses it by name, and
  `swift` is always refused as Darwin-only

### Requirement: A tooling layer is refused in VM mode

A tooling layer (`up --tools` or the user configuration's `[tools]`) SHALL NOT be
composed into a guest. `up --vm` SHALL refuse one at layer `config`, naming where
it was asked for, before it creates any state. It SHALL NOT start the sandbox
without the layer's commands. `remove-tooling-layer` retires the layer for every
backend, so VM mode doesn't add it first.

#### Scenario: A user tooling layer in VM mode

- **WHEN** the user configuration names a tooling layer, or `--tools` does, and
  `up --vm` runs
- **THEN** it exits with the config exit code, names the source, and points at the
  project's environment

### Requirement: The manifest's hooks run in the guest

`up --vm` SHALL run `hooks.post_create` in the guest after the create, and again
at the next `up` if it has not succeeded, and `hooks.post_start` at every start.
Both SHALL run as sandbox sessions do, with the same environment and network
policy, in the project root. No session SHALL be admitted until they finish. A
failing hook SHALL stop the VM and fail `up` at layer `keeper`, naming the hook,
and its output SHALL appear in `logs`. `--skip-hooks` SHALL run neither.

#### Scenario: A hook fails

- **WHEN** `post_create` exits non-zero during `devcroft up --vm`
- **THEN** `up` exits with the keeper exit code and names `post_create`
- **AND** `post_start` does not run, and the next `up --vm` runs `post_create` again

#### Scenario: A session arrives while a hook runs

- **WHEN** `devcroft exec` runs while `up --vm` is still in a hook
- **THEN** it is refused, saying that the hooks have not finished

### Requirement: Manifest keys a guest cannot honor are named

`up --vm` SHALL refuse at layer `config`, before creating state, a
`[runtime] generation` this devcroft doesn't embed, as native does, and
`[ssh] forward_agent`. No manifest key SHALL be dropped in silence.

#### Scenario: The project pins another runtime generation

- **WHEN** `[runtime] generation` differs from the one devcroft embeds and
  `up --vm` runs
- **THEN** it exits with the config exit code, naming both generations

### Requirement: Guest sessions run as the sandbox's own user

The guest keeper and every session, hook and SSH login it starts SHALL run as the
user `[identity] user` names, with uid and gid 1000, as on native Linux, and SHALL
NOT be able to become root. The guest SHALL have `/etc/passwd`, `/etc/group` and
`/etc/hosts` naming only that user and its loopback, shown by `policy --render --vm`
with origin `identity`. Root's capabilities SHALL be dropped; `CAP_NET_BIND_SERVICE`
SHALL stay only when a declared port is below 1024. Files in the shared directories
SHALL belong to the sandbox's user in the guest and to the host's user on the host.
A preparation VM, which runs no session, MAY stay root.

#### Scenario: A session asks who it is

- **WHEN** `[identity] user` is `alice` and a guest session runs `id -un; id -u`
- **THEN** it prints `alice` and `1000`

#### Scenario: A guest session writes to the project

- **WHEN** a guest session creates a file in the project
- **THEN** the file belongs to the user who ran `up` on the host

### Requirement: Declared loopback ports apply in the guest

Sessions SHALL be able to listen on and connect to the TCP ports that
`[network] ports` and `[network.services]` declare, and every port with
`loopback = "any"`. Any other port SHALL be denied. The guest's own services SHALL
NOT hold a declared port; the egress relay's port SHALL be refused by name when the
sandbox has egress. `policy --render --vm` SHALL show each port with its origin, and
a changed set SHALL restart a running VM at the next `up --vm`.

#### Scenario: A development server

- **WHEN** the manifest declares port 8080 and a guest session listens on it
- **THEN** another session connects to it, and the host reaches it through
  `devcroft ssh -N -L`

#### Scenario: An undeclared port

- **WHEN** a guest session listens on a port the manifest doesn't declare
- **THEN** the bind is denied, as it is natively

### Requirement: A slow machine does not fail a VM start

The time the helper spends verifying boot artifacts SHALL NOT count against the
limit on booting the guest. The helper SHALL verify each artifact's digest once
per boot, after it restricts itself and before the VM can read the artifact.

#### Scenario: Verification is slow

- **WHEN** hashing a project's store disk takes longer than the boot limit
- **THEN** `up --vm` still waits the whole boot limit for the guest afterwards

### Requirement: A provider the guest target cannot use is refused by name

When the provider, its lock or one of its packages cannot be resolved for the
guest target, `up --vm` SHALL fail at layer `provider`, naming the provider and
what is missing. It SHALL NOT substitute the bundle's tools, re-lock silently or
fall back to the native runtime.

#### Scenario: The lock covers only Darwin

- **WHEN** a project's lock has no `aarch64-linux` entries
- **THEN** `up --vm` exits with the provider exit code and names the missing target
- **AND** no guest session starts

#### Scenario: A provider is not yet qualified for the VM path

- **WHEN** the manifest names a provider the VM path has not requalified
- **THEN** `up --vm` refuses, saying that provider is not yet supported in VM mode
- **AND** the message differs from the one for a provider that is out of scope

### Requirement: The guest shell resolves in the native order

The guest's shell SHALL resolve in the order native uses: one on the
environment's `PATH` inside the provider's closure, then a `bin/sh` from the
closure's requisites, then devcroft's runtime `sh` at a recorded generation. SSH
login sessions, `devcroft shell`'s fallback and service commands SHALL use that
shell. A shell from the guest image's own base SHALL NOT be selected ahead of
these.

#### Scenario: The environment provides bash

- **WHEN** the provider's closure puts `bash` and `sh` on `PATH`
- **THEN** the guest's recorded shell is that closure path, as it is natively

#### Scenario: The environment provides no shell

- **WHEN** the provider's environment and closure contain no `sh`
- **THEN** the guest's shell is devcroft's runtime `sh`, recorded with its generation

### Requirement: The guest base userland matches native resolution

For every name in the base-runtime list (`docs/base-runtime.md`), the guest SHALL
resolve by name and by absolute path in the same order as native: the provider's
executables first, then devcroft's runtime utilities at the same generation, and
otherwise absent. The guest SHALL carry devcroft's runtime built for its target,
at the generation the host's devcroft would use natively.

#### Scenario: The environment declares GNU coreutils

- **WHEN** the provider's environment includes `coreutils`
- **THEN** `ls`, `cat` and the rest resolve to that closure in the guest

#### Scenario: A base name has no source

- **WHEN** neither the environment nor devcroft's runtime provides `grep`
- **THEN** `grep` is absent in the guest, as it is natively, rather than resolving to
  a binary from the guest image

### Requirement: The provenance record is the same for both runtimes

`up` and `status` SHALL report, for a VM instance, the same per-name provenance
record native reports (`closure:`, `provider:<name>:` for mise and pixi,
`runtime:gen-N:`, absent with its reason),
computed from what the guest is actually given. A test SHALL run every base name
in both lookup forms inside a real guest and check the record against it.

#### Scenario: Comparing records

- **WHEN** the same project runs natively and in a VM
- **THEN** each base name's provenance kind matches between the two records

#### Scenario: The record disagrees with the guest

- **WHEN** a name resolves in the guest to a source the record does not show
- **THEN** the qualification test fails

### Requirement: Sessions start in the matching guest directory

`exec`, `shell` and `ssh` SHALL start in the guest path equal to the host working
directory, as native starts in the host working directory. A host directory
outside the shared directories SHALL start at the project root and say so.

#### Scenario: Running from a subdirectory

- **WHEN** `devcroft exec -- pwd` runs from `<project>/crates/core`
- **THEN** it prints `<project>/crates/core`

### Requirement: The workspace, HOME and TEMP are the native ones, shared live

A VM instance SHALL share into the guest, read-write and live, the host
directories a native sandbox uses: the project root, the sandbox's HOME
(`<project>/.devcroft/<name>/home`) and the sandbox's own scratch directory. Each
SHALL appear in the guest at the same absolute path it has on the host. A
session's `HOME` SHALL name the shared HOME, and `TMPDIR`, `TMP` and `TEMP` SHALL
name the shared scratch directory, as natively.

#### Scenario: An edit on the host

- **WHEN** a file in the project is edited or deleted on the host
- **THEN** a running guest session sees the change without any transfer command

#### Scenario: A tool writes to HOME

- **WHEN** a guest session writes `~/.config/tool/settings`
- **THEN** the file is at `<project>/.devcroft/<name>/home/.config/tool/settings` on
  the host, where a native session of the same sandbox would have written it

#### Scenario: Scratch is per sandbox

- **WHEN** two sandboxes run, one native and one in a VM
- **THEN** each sees only its own scratch directory, as two native sandboxes do

### Requirement: The share is qualified before it is relied on

The `virtio-fs` share SHALL pass a qualification on macOS ARM64 before the
`microvm` branch merges: small-file build time against the accepted thresholds,
case-insensitive host versus Linux semantics, uid and mode mapping, symlinks
pointing outside a share, change notification, and helper or guest crash during
writes. A behavior that differs from native SHALL be listed in
`docs/known-gaps.md`.

#### Scenario: A symlink points out of the share

- **WHEN** a guest creates a symlink in the project to a host path outside the three
  shared directories and follows it
- **THEN** the guest cannot read or write that host path

### Requirement: Removing a VM sandbox removes what native removes

`rm` on a VM instance SHALL remove the guest's private disks and controller state
and the sandbox's HOME, as native `rm` removes its artifact directory, and SHALL
NOT touch the project's own files. It SHALL require `--yes` when stdout is not a
terminal.

#### Scenario: Removing a VM sandbox

- **WHEN** `devcroft rm --yes <name>` runs for a VM instance
- **THEN** the project's files are unchanged, and the sandbox's HOME and VM state
  are gone
