## ADDED Requirements

### Requirement: Artifact installers run confined
An artifact-tier provider's installer (`mise install --locked`, `pixi install
--locked`) SHALL run in a process that applies its materialization policy to
itself before the installer starts. No installer of an artifact-tier provider
SHALL run on the host without that policy. The installer's environment SHALL
be built from an explicit allowlist, with an isolated `HOME` inside the
staging directory.

#### Scenario: Sentinel runtime
- **WHEN** a locked tool's executables write a marker to the caller's home if run, and the backend runs the tool during installation
- **THEN** after `up` the marker is absent from the caller's home
- **AND** the installation succeeds or fails with the denied path named

#### Scenario: Post-install step runs confined
- **WHEN** a Conda package's post-link script or a tool's post-install step writes inside its own prefix
- **THEN** the write succeeds and the object contains it

### Requirement: Materialization writes only its own staging directory
The materialization policy SHALL grant write access only to the staging
directory of the object being built and a scoped temporary directory. It
SHALL grant read access only to the staged inputs, the recorded provider
binary, devcroft's runtime, the host loader and libc family, and, when the
lock has editable or path dependencies, the project directory read-only. The
staging directory is the object's own final path, unpublished until its
receipt exists. It
SHALL NOT grant the caller's home, other store objects, other staging
directories, `/usr/bin` or the host's `PATH`.

#### Scenario: Installer tries to change another object
- **WHEN** an installer writes to another object in the store
- **THEN** the write is refused, the other object is unchanged, and `up` names the path and the rule

#### Scenario: Editable dependency is read, not written
- **WHEN** a pixi lock installs the project itself as an editable package
- **THEN** the project directory is readable during materialization and no file in it is created or changed

### Requirement: Materialization reaches only derived hosts
The materialization process SHALL reach the network only through a proxy of
its own. The proxy SHALL allow only the hosts named by URLs in the selected
lock entries, the measured fixed hosts of each backend in use, and the hosts of
`[[credentials.broker]]` entries the lock needs. `[provisioning.network]
allow` SHALL NOT apply to it, and none of its egress SHALL carry into
sessions.

#### Scenario: Host outside the derived list
- **WHEN** an installer connects to a host neither the lock nor its backend's measured list names
- **THEN** the connection is refused and `up` fails at layer `provider`, exit code 3, naming the host

#### Scenario: Session after materialization
- **WHEN** a session in the finished sandbox connects to a host only materialization was allowed
- **THEN** the connection follows the sandbox's own `[network]` policy

### Requirement: No stored credential reaches an installer
The installer SHALL NOT be able to read a stored credential of the caller:
not the caller's home, netrc or tool configuration, not credential variables
from the caller's environment and, on macOS, not the keychain. For an
installer that links a keychain store, the keychain SHALL be denied by the
policy, not by environment. An installer whose TLS needs the security
services SHALL be admitted only if it links no keychain store, as recorded
for its qualified version. A
host that needs authentication SHALL be served by a `[[credentials.broker]]`
entry, whose header the materialization proxy injects on the entry's route
without the installer holding the value. The installer SHALL be pointed at
that route through its own settings, never by rewriting the lock, and a
`CONNECT` tunnel SHALL carry no injected credential.

#### Scenario: Keychain holds a credential for a channel
- **WHEN** the macOS keychain holds a credential for a locked channel's host and no broker is configured
- **THEN** the installer does not present it, and a host that requires it fails with a hint naming `[[credentials.broker]]`

#### Scenario: Brokered private channel
- **WHEN** a `[[credentials.broker]]` entry covers a private channel's host
- **THEN** materialization succeeds, and neither the object, the log nor the installer's environment contains the credential's value

### Requirement: Objects are sealed host-side
devcroft SHALL publish an object only after the installer exits 0 and a
host-side check of its installed content finds: no symlink resolving outside
it or to nothing, no setuid, setgid, device, FIFO or socket file, no
hard-linked file with a link outside the object, and staged lock and manifest
copies byte-identical to the inputs. Publication SHALL remove write
permission from the content, record its digest, and publish the object by
atomically renaming its receipt into place under the object's lock. An object
without a receipt SHALL never be referenced. A failed or rejected object
SHALL be removed.

#### Scenario: Installer leaves an escaping symlink
- **WHEN** an installer creates a symlink that resolves outside its object
- **THEN** the object is not published and `up` names the link

#### Scenario: Interrupted materialization
- **WHEN** `up` is killed during materialization
- **THEN** no sandbox references a partial object, and the next `up` builds it again

### Requirement: Materialization failures are attributed
A failed materialization SHALL fail at layer `provider`, exit code 3, before
keeper startup. It SHALL name each path or host the policy refused, with the
rule that decided it, and SHALL point to `devcroft logs` for the installer's
output.

#### Scenario: Source build needs an undeclared compiler
- **WHEN** a package builds from source and the environment declares no compiler
- **THEN** `up` fails naming the missing tool, and the host's compiler is not used
