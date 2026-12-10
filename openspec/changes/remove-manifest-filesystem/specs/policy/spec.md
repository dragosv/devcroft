## ADDED Requirements

### Requirement: The workspace grant is devcroft's rule
Every session policy SHALL grant the project root read-write with origin
`workspace`. A session policy is the policy a sandbox's keeper applies to
itself and its sessions, which `policy --render` shows; the provisioning
context inherits its filesystem rules. No manifest key SHALL be the grant's
source. Baseline denials SHALL still win over the workspace grant, and the
sandbox's `.devcroft/<name>/` directory SHALL stay read-only except `home` and
`run`.

For a fleet agent, the project root SHALL be the agent's clone: at
`/workspace` under the minimal-root strategy, and at the clone's host path
under the host-root strategy (`--host-root`), as `add-linux-agent-fleet`'s
fixed workspace path requirement records and reports.

The confined materialization policy (`add-confined-materialization`) is not a
session policy, and this requirement doesn't apply to it. It keeps its own
contract: no workspace grant, and the project directory read-only only when
the lock has editable or path dependencies, with origin
`materialization:<provider>`.

This requirement supersedes `add-manifest-approval` D6 and its "workspace"
policy requirement, which it makes unconditional.

#### Scenario: Rendered workspace grant
- **WHEN** the user runs `policy --render` for any sandbox
- **THEN** the project root appears under `filesystem.allow` with origin
  `workspace`

#### Scenario: Denied and permitted writes
- **WHEN** a session writes a file in the project root
- **THEN** the write succeeds
- **AND** a write to a path outside the project root and every other grant is
  refused by the kernel, on Linux and on macOS

#### Scenario: The artifact directory stays read-only
- **WHEN** a session writes into `.devcroft/<name>/` outside `home` and `run`
- **THEN** the write is refused, although the workspace grant covers the
  directory

#### Scenario: Fleet agent with a minimal root
- **WHEN** a fleet agent starts on its clone under the minimal-root strategy
- **THEN** its policy grants the clone read-write with origin `workspace`,
  reachable inside as `/workspace`

#### Scenario: Fleet agent with the host's root
- **WHEN** a fleet agent starts on its clone with `--host-root`
- **THEN** its policy grants the clone read-write with origin `workspace`, at
  the clone's host path, and the strategy is recorded and reported

#### Scenario: Materialization has no workspace grant
- **WHEN** an artifact-tier provider materializes a lock with no editable or
  path dependency
- **THEN** the materialization policy grants no project path, and no rule in it
  has origin `workspace`

### Requirement: A project root that overlaps a baseline denial is refused
`up`, `policy --render`, `why` and `fleet up` SHALL compare the canonical
project root with every baseline-denied path by path components, whether or
not that path exists. A denied path that doesn't exist SHALL be resolved by
canonicalizing its deepest existing ancestor and appending the remaining
components. When the root equals, contains or lies inside a baseline-denied
path, the command SHALL fail at layer `config` with exit code 2, naming the
root and a denied path it overlaps, before any state is created. This SHALL
hold on Linux and on macOS.

#### Scenario: Manifest at the home directory
- **WHEN** `devcroft.toml` sits in a home directory that contains `.ssh`
- **AND** the user runs `devcroft up`
- **THEN** `up` fails at layer `config` naming the root and `~/.ssh`
- **AND** `devcroft policy --render` and `devcroft why` fail the same way

#### Scenario: A fresh home directory
- **WHEN** `devcroft.toml` sits in a home directory that has no `.ssh`, no
  `.aws`, no `.config/gcloud`, no `.kube` and no devcroft data directory yet
- **AND** the user runs `devcroft up`
- **THEN** `up` fails at layer `config` naming the root and a denied path under
  it
- **AND** devcroft's data directory still doesn't exist

#### Scenario: Root inside a credential directory
- **WHEN** the project root is `~/.ssh/proj`
- **AND** the user runs `devcroft up` or `devcroft fleet up`
- **THEN** the command fails at layer `config` naming the root and `~/.ssh`,
  and no sandbox is granted any path under `~/.ssh`

#### Scenario: Root reached through a symlink
- **WHEN** the project root is a symlink whose target contains a
  baseline-denied path
- **THEN** the comparison uses the canonical target, and the commands fail as
  above

### Requirement: Effective grants are checked again before the backend
After a session policy is composed (the workspace grant, provider, runtime,
trust-store, identity, fleet, agent and legacy tooling grants included),
devcroft SHALL resolve every filesystem grant to its canonical path and
compare it, by path components, with every baseline-denied path, resolved as
the root check resolves them. When a grant equals, contains or lies inside a
baseline-denied path, the policy SHALL NOT reach the backend: `up` and
`fleet up` SHALL fail before any keeper applies it, naming the grant as
written, its canonical path, its origin and the denied path. The layer SHALL be
`config` for origin `workspace`, `provider` for `provider:<name>`,
`trust-store` and `tools:<provider>`, and `backend` for any other origin. This
SHALL hold on Linux and on macOS, although Seatbelt could subtract the denial.
The early root check SHALL stay, so a root overlap still fails before any
provider runs. `policy --render` and `why` SHALL fail the same way for a
policy they compile; for a running generation they show its recorded artifact
as it is.

#### Scenario: A provider grant reaches a credential directory through a symlink
- **WHEN** a test provider declares a read-only grant of a path outside `HOME`
  that is a symlink to `~/.aws`
- **AND** the user runs `devcroft up`
- **THEN** `up` fails at layer `provider` naming the grant, its canonical path
  under `~/.aws`, its origin and `~/.aws`, and no keeper starts

#### Scenario: A grant that contains a denied path
- **WHEN** a composed grant's canonical path is a directory that contains
  devcroft's data directory
- **THEN** the policy doesn't reach the backend, and the command names both
  paths

#### Scenario: A grant beside a denied path
- **WHEN** a provider grants a directory under `HOME` that neither contains nor
  lies inside a baseline-denied path
- **THEN** the check passes, and `policy --render` shows the grant with its
  origin

### Requirement: Credential directories are denied unconditionally
The policy SHALL deny read and write access to devcroft's data directory and
to the known credential directories (`~/.ssh`, `~/.aws`, `~/.config/gcloud`,
`~/.kube`) in every sandbox. No manifest content SHALL change this in a
generation compiled by this release. A generation compiled before it keeps its
policy until it's recreated, and `why` answers for that generation from its
recorded artifact (cli spec).

This requirement supersedes the "unless explicitly allowed" condition in
`add-mvp-core`'s "Baseline denials" requirement.

#### Scenario: Explaining the denial
- **WHEN** no sandbox is running, or the running generation was compiled by
  this release
- **AND** the user runs `why --path ~/.ssh/id_rsa --op read`
- **THEN** the output is `DENIED` with origin `baseline`, whatever the manifest
  says

#### Scenario: A legacy generation that granted the path
- **WHEN** a generation started before this change with
  `[filesystem] read = ["~/.ssh"]` is still running, with a recorded artifact
  whose digest matches
- **AND** the user removes the table and runs
  `why --path ~/.ssh/id_rsa --op read`
- **THEN** the answer comes from the recorded artifact: `ALLOWED` with origin
  `manifest:filesystem.read`
- **AND** `status` prints the line that names `devcroft up --recreate`

### Requirement: Every path-bearing grant has an origin devcroft owns
Every filesystem rule in a newly compiled session policy SHALL have one of
these origins: `workspace`, `baseline`, `runtime:gen-N`, `provider:<name>`,
`trust-store`, `identity`, `pid-namespace`, `fleet:clone`, `agent:<recipe>`,
`manifest:ssh.forward_agent`, or, until `remove-tooling-layer` lands,
`tools:<provider>`. Every filesystem rule in a confined materialization policy
SHALL have one of `baseline`, `runtime:gen-N`, `provider:<name>`,
`trust-store`, `materialization:<provider>` or
`materialization:<provider>:<backend>`. A later change SHALL add an origin to
these lists, and to the table in `docs/invariants.md`, before any rule carries
it. No filesystem rule SHALL have an origin that starts with `manifest:` other
than `manifest:ssh.forward_agent`, which SHALL grant only the socket that the
host's `SSH_AUTH_SOCK` names, read-only, and only when
`[ssh] forward_agent = true`.

A `trust-store` grant SHALL name a bundle that devcroft writes for the
generation, holding only the certificates it parsed from the file the
provider's environment names. The session SHALL be able to read the bundle and
not write it. The named file itself SHALL NOT be granted. devcroft SHALL read
the named file whole, up to a fixed limit. A file over that limit SHALL be
refused, never truncated. A file that lies under `HOME`, holds a private key or
holds no certificate SHALL be refused too. Each refusal SHALL print one warning
that names the variable, the reason and the fallback. The same rules SHALL
apply to the host's system bundle when the environment names none.

#### Scenario: A closure sandbox's render
- **WHEN** the user runs `policy --render` for a nix sandbox after `up`, with a
  manifest that doesn't set `[ssh] forward_agent`
- **THEN** every rule under `filesystem.allow`, `filesystem.read` and
  `filesystem.deny` has an origin from the session list
- **AND** none has an origin that starts with `manifest:`

#### Scenario: A forwarded SSH agent
- **WHEN** the manifest sets `[ssh] forward_agent = true` and the host's
  `SSH_AUTH_SOCK` names a socket
- **THEN** that socket alone is under `filesystem.read`, with origin
  `manifest:ssh.forward_agent`
- **AND** no other filesystem rule has an origin that starts with `manifest:`

#### Scenario: A repository names a certificate bundle
- **WHEN** the provider's environment, defined by the repository, sets
  `SSL_CERT_FILE` to a PEM certificate bundle outside every grant
- **THEN** the sandbox gets a bundle that devcroft wrote from that file's
  certificates, granted read-only with origin `trust-store`
- **AND** `SSL_CERT_FILE` inside the sandbox names that bundle, and the named
  file is not granted

#### Scenario: A bundle with other content
- **WHEN** the named file holds certificates and also other text, such as a
  comment block with a token
- **THEN** the sandbox's bundle holds only the certificates, and no byte of the
  other text is readable inside the sandbox

#### Scenario: A bundle over the read limit
- **WHEN** the named file is larger than the read limit, with a certificate in
  its first bytes
- **THEN** nothing is granted, and `up` prints one warning that names the
  variable, the size limit and the fallback

#### Scenario: A repository names something else
- **WHEN** the provider's environment sets `SSL_CERT_FILE` to a file that holds
  a private key, holds no certificate, or lies under `HOME`
- **THEN** nothing is granted, and `up` prints one warning that names the
  variable, the reason and the fallback
- **AND** the warning doesn't suggest a manifest key
