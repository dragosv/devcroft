## ADDED Requirements

### Requirement: The rendered VM authority is the enforced authority

`policy --render` for a VM instance SHALL be computed from the same compiled
authority the controller hands to the host proxy, the helper and the guest. Every
rendered grant SHALL carry its real origin. A project request without a matching
user grant SHALL render as a request that was not granted, never as granted.

#### Scenario: A manifest asks for a host nobody granted

- **WHEN** a project's `network.allow` names a host and no user grant covers it
- **THEN** the render shows it as requested and not granted
- **AND** the host proxy refuses it

#### Scenario: Comparing render and enforcement

- **WHEN** a test compiles authority for an instance and inspects the proxy's
  allowlist and the launch record
- **THEN** both equal what `policy --render` printed

### Requirement: Project-controlled keys do not move host values into a VM

A VM instance SHALL NOT receive a host environment value because a
project-controlled key (`[env] forward`, `[env.vars]` referencing the host, or an
imported definition) asks for it. Such a value SHALL require a user-owned grant
bound to the project identity. `up` SHALL name every host-sourced value that
reaches the guest.

#### Scenario: A repository forwards a cloud secret

- **WHEN** an unreviewed project's manifest lists `AWS_SECRET_ACCESS_KEY` under
  `[env] forward` and no user grant names it
- **THEN** the variable is absent in the guest
- **AND** `up --vm` reports the refused name and the grant that would allow it

#### Scenario: A granted forward

- **WHEN** a user grant allows a forwarded name for that project
- **THEN** the guest receives it and `up` lists it among delivered values

### Requirement: The guest's host write access equals native's

A VM guest, including guest root, SHALL be able to reach on the host only the
directories a native sandbox of the same project can write: the project root, the
sandbox's HOME and its scratch directory. The helper's host confinement SHALL
grant those and no other host path. The threat model SHALL describe the guest's
reach into the checkout in the same terms as a native sandbox's.

#### Scenario: Guest root reaches for another host path

- **WHEN** guest root tries to read or write a host path outside the three shared
  directories, through the share, a symlink or a device
- **THEN** the attempt fails, and a positive control in a shared directory succeeds

### Requirement: Manifest approval applies in VM mode

`up --vm` SHALL admit the checkout as native `up` does (`add-manifest-approval`).
The user's `[credentials] env` and `[[credentials.broker]]` SHALL reach a VM only
when `devcroft trust` approved the checkout's exact manifest, and `up` SHALL name
each one it withheld. `runtime grant` SHALL NOT count as that approval.

The guest SHALL NOT read or write `devcroft.toml` or the checkout identity, and
in an untrusted checkout SHALL NOT write the Git state native protects. The host
SHALL enforce this, outside the guest, for case aliases of those paths too. A
host that cannot enforce it SHALL refuse to boot the VM.

A session SHALL be refused with exit code 2 when the instance started approved
and that approval no longer holds.

#### Scenario: An unapproved checkout

- **WHEN** a user with `[credentials] env` runs `up --vm` in a checkout they granted
  hosts to but did not approve
- **THEN** the VM starts without the credential and `up` names it as withheld

#### Scenario: A guest writes protected paths

- **WHEN** a guest in an untrusted checkout writes `.git/config`, `.GIT/CONFIG` or
  `.git/hooks/pre-commit`, renames `.git`, or reads `devcroft.toml`
- **THEN** each operation fails
- **AND** writing another file in `.git` and in the project succeeds

#### Scenario: The approval is revoked

- **WHEN** an instance started approved and the user runs `devcroft trust --revoke`
- **THEN** a new `exec`, `shell` or `ssh` session is refused with exit code 2
- **AND** the next `up --vm` restarts it without the user's credentials

### Requirement: Task evidence reflects the reachable path

A task in a VM change SHALL be marked done only when the behavior it names is
reachable from the command a user runs, and its evidence SHALL cite that path.
A component that exists only as a tested library function SHALL be recorded as
such, with the task left open.

#### Scenario: Reviewing a done task

- **WHEN** a done task cites a function as evidence
- **THEN** the function is called on the corresponding CLI path, or the task is open

### Requirement: Evaluation evidence records every run of a row

An evaluation result SHALL list every run of each row it reports, including
failed and excluded runs with the reason, so that a passing row is not reported
from one run while earlier failures of the same configuration are omitted.

#### Scenario: A row passed after failing

- **WHEN** a configuration failed a case in earlier runs and passed in a later one
- **THEN** the result lists both, and its status reflects the failures until they
  are explained
