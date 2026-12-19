## ADDED Requirements

### Requirement: The runtime shell answers to bash only through an agent's own path
In a session, the runtime shell SHALL be reachable under the name `bash` only
through a link in a directory of its own, whose full path devcroft gives to an
agent whose recipe declares `shell_env`. That directory SHALL NOT be on `PATH`,
in the runtime directory or in the namespace, and SHALL be read-only inside the
sandbox, shown by `policy --render` with origin `agent:<recipe>`. It SHALL exist
only while the agent's recorded shell is that link. `bash` by name, `/bin/bash`
and `#!/usr/bin/env bash` SHALL NOT reach the runtime shell, in the agent's own
processes as well. Under the name `bash` the shell SHALL accept bash syntax and
SHALL evaluate no startup file it wasn't told to.

#### Scenario: bash by name still fails
- **WHEN** a sandbox uses the private link, and a session or the agent's Bash
  tool runs `bash -c true`, `/bin/bash -c true` or a script that starts with
  `#!/usr/bin/env bash`
- **THEN** each fails, and neither the runtime shell nor a host bash runs it

#### Scenario: The sandbox can't change the link
- **WHEN** a process in the sandbox tries to replace, remove or rename the link
  or its directory
- **THEN** the operation is denied
- **AND** the same process can write to the project's directory

#### Scenario: The environment gains a bash
- **WHEN** the project adds `bash` to its environment, and `up --recreate` runs
- **THEN** the private directory is gone, and the agent runs the environment's
  `bash`

#### Scenario: A sandbox without such an agent
- **WHEN** a sandbox has no agent, or its recipe doesn't declare `shell_env`
- **THEN** it has no private `bash` link
