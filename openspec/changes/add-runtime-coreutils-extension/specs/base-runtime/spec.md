## ADDED Requirements

### Requirement: The next generation extends the coreutils floor
The runtime inventory of the generation this change introduces (4 if it lands
before `add-runtime-git-history`, otherwise 5) SHALL be the inventory of the
generation before it plus the admitted names among these uutils applets, at
the same pinned upstream version as the floor:
`timeout`, `expr`, `nproc`, `base64`, `od`, `du`, `install`, `paste`, `comm`,
`fold`, `dd`, `truncate`, `printenv`, `whoami`, `kill`, `sha256sum`, `md5sum`,
`cksum`. Only names admitted by a recorded decision SHALL be included. A name
the decision rejects SHALL stay out without blocking the others. The
inventory, its count and every per-name test SHALL be derived from the
admitted list, never from all 18. Each admitted name SHALL be dispatched,
isolated and wrapped exactly as the floor's applets are.

#### Scenario: A pixi sandbox without coreutils
- **WHEN** `timeout` is admitted, and a pixi sandbox whose environment declares no `coreutils` runs `timeout 1 sleep 5`
- **THEN** the runtime's `timeout` runs, the command exits with status 124, and provenance records `timeout` as `runtime:gen-N`, where N is the new generation

#### Scenario: The project still wins
- **WHEN** `sha256sum` is admitted, and a nix sandbox runs `sha256sum` by name
- **THEN** GNU coreutils' `sha256sum` from the closure runs, not the runtime's

#### Scenario: A rejected name stays out
- **WHEN** the admission decision rejects one name
- **THEN** the new generation's inventory omits it, its count is one less, no test expects it, and `docs/base-runtime.md` lists it as rejected, with the reason

#### Scenario: A project pinned to generation 3
- **WHEN** a project pins `[runtime] generation = 3` and runs `up` with a binary that carries this change
- **THEN** `up` refuses it, naming generation 3 and the new generation

### Requirement: timeout is admitted only if session cleanup reaches it
`timeout` SHALL be admitted only if, on Linux and on macOS, cancelling a
session that runs it leaves no process of that session alive. That SHALL hold
when `timeout` is the session's command, and when a shell that stays running
and waits for it is the session's command. The wrapper, its child and the
child's descendants SHALL all be gone after the keeper's cleanup (its signals
to the session, then its escalation after the grace period). If either case
leaves a process, `timeout` SHALL be rejected, with that result as the
reason, unless a change that makes the keeper's cleanup reach it lands first.

#### Scenario: Cancelled when launched directly
- **WHEN** `timeout` is admitted, and the session `devcroft exec -- timeout 60 sh -c 'sleep 300 & sleep 300'` is interrupted
- **THEN** after the keeper's cleanup no process of that session remains: neither `timeout`, nor its `sh`, nor either `sleep`

#### Scenario: Cancelled under a waiting shell
- **WHEN** `timeout` is admitted, and the session `devcroft exec -- sh -c 'timeout 60 sh -c "sleep 300 & sleep 300"; echo done'` is interrupted
- **THEN** after the keeper's cleanup no process of that session remains: neither the outer `sh`, nor `timeout`, nor its `sh`, nor either `sleep`

#### Scenario: A timeout that escapes cleanup
- **WHEN** qualification finds a process of a cancelled session alive in either case
- **THEN** `timeout` is left out of the new generation's inventory, and `docs/base-runtime.md` lists it as rejected, with the measured result

### Requirement: The next base names revision covers the extended floor
The base names revision this change introduces (2 if it lands before
`add-runtime-git-history`, otherwise 3) SHALL be the revision before it plus
every name admitted to the new generation's inventory. Each added name SHALL have the same lookup forms
(`/bin/<name>`, `/usr/bin/<name>`), provenance records, Linux view links and
macOS exec redirect as a revision-1 name. No manifest SHALL obtain a host
copy of an added name. After `remove-manifest-filesystem`, a manifest can
grant no host path at all. Until that change lands, a grant of an added name
directly under a host `bin` directory SHALL be refused for a non-native
sandbox, at layer `config` (`HostToolGrant`).

#### Scenario: Absolute path follows the name
- **WHEN** `nproc` is admitted, and a flox sandbox on Linux executes `/usr/bin/nproc`
- **THEN** it runs what `nproc` resolves to by name, and both lookup forms have the same provenance

#### Scenario: A host grant of an added name is refused
- **WHEN** `base64` is admitted, `remove-manifest-filesystem` has not landed, and a mise manifest lists `/usr/bin/base64` in `filesystem.read`
- **THEN** `up` fails at layer `config` with exit code 2, naming `base64` and the remedy of adding it to the environment
