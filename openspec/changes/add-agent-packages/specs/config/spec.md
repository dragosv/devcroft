## ADDED Requirements

### Requirement: Agent selection in the user configuration
The user configuration SHALL accept an `[agent]` table with `name`, naming a
recipe, an optional `version`, an optional `auth` (a mode qualified for that recipe and platform), and an optional `strip_runtime_env` list. Unknown keys or unsupported `auth` values SHALL fail at layer
`config`. `devcroft up --agent <recipe>` (and `--agent-auth <mode>`), `--no-agent`
and `--agent-from-config` SHALL choose explicitly (`--agent`, `--no-agent`,
`--agent-from-config` and `--agent-upgrade` being mutually exclusive,
`--agent-auth` without a resulting agent failing at layer `config`, and
`--agent-from-config` with no `[agent]` in the user configuration failing at
layer `config` naming `--no-agent`). For a brand-new sandbox (no `Meta`
on disk), an explicit flag or `[agent]` SHALL be recorded in `Meta`. For any
existing sandbox (`Meta` on disk, whether running or stopped), changing the
effective selection away from `Meta`'s recorded state — including adding an
agent to an `Unset` or `Disabled` sandbox — SHALL require `--recreate`, failing
at layer `config` without it. Without flags, plain `up`, auto-up and `up
--recreate` SHALL keep a recorded `Selected` or `Disabled` choice; for a sandbox
with `Unset`, plain `up` and auto-up SHALL keep `Unset` (no agent) while `up
--recreate` SHALL read and record `[agent]`. Switching to another recipe SHALL
NOT carry over the previous recipe's `version` or `auth` mode, and SHALL consult
`[agent]`'s `version` and `auth` when `[agent]` names the new recipe. Plain `up`
and `up --recreate` without a selection flag SHALL run the resolved recipe
recorded in `Meta` (re-materializing its object when absent), even when this
devcroft would resolve the selection differently or no longer ships it, so
recreation never changes the agent's bytes, hosts or auth on its own. Adopting
what this release resolves for the recorded selection SHALL require `up
--recreate --agent-upgrade`, which prints the changed artifacts, hosts and
auth before applying them; `--agent-upgrade` without `--recreate` SHALL fail at
layer `config` naming `--recreate`. The project's `devcroft.toml` SHALL NOT be read
for agent selection, an `[agent]` table there SHALL fail at layer `config`
pointing to the user configuration, and selecting an agent SHALL NOT change the
project's provider or its resolved environment.

#### Scenario: Flag overrides configuration
- **WHEN** the user configuration names `fixture-agent` and `up --agent opencode` is run
- **THEN** the sandbox gets the `opencode` recipe and records that explicit selection

#### Scenario: Opting out survives recreate
- **WHEN** the user configuration names a recipe and the user runs `up --no-agent`, then `down`, then `up`, then `up --recreate`
- **THEN** the sandbox has no agent rules, hosts or broker after each

#### Scenario: Recreate keeps the recipe and the mode
- **WHEN** the configuration's default is `fixture-agent` and a sandbox brought up with `--agent opencode --agent-auth api-key` is recreated without flags
- **THEN** it still runs `opencode` under `api-key`

#### Scenario: Adopting the default
- **WHEN** that sandbox is brought up with `up --agent-from-config --recreate`
- **THEN** it runs `fixture-agent` and records that selection

#### Scenario: Changed default
- **WHEN** the user edits `[agent] name` or `version` and runs plain `up` or `up --recreate` on a sandbox with a recorded selection
- **THEN** its agent is unchanged, and `status` says the default differs and names `--agent-from-config`

#### Scenario: Sandbox that never had a selection
- **WHEN** a sandbox was created before `[agent]` was configured, stopped with `down`, and plain `up`, `up --agent fixture-agent` (without `--recreate`), then `up --recreate` run
- **THEN** plain `up` adds no agent or host, `up --agent fixture-agent` without `--recreate` fails naming `--recreate`, and `up --recreate` applies and records `[agent]`

#### Scenario: Switching recipes drops the old version
- **WHEN** a sandbox pinned to version 1 of a fixture recipe is recreated with a different recipe configured at version 2
- **THEN** it selects version 2 and the authentication mode applicable to the new recipe

#### Scenario: Recorded recipe no longer shipped
- **WHEN** a sandbox is down, devcroft is upgraded to a release without its recipe version, and plain `up` runs
- **THEN** it runs the recorded recipe, re-materialized if its object is gone

#### Scenario: Recreation is not an upgrade
- **WHEN** devcroft is upgraded to a release whose recipe for the recorded selection has new artifacts and hosts, and `up --recreate` runs without selection flags
- **THEN** the sandbox runs the recorded recipe with its recorded hosts, and `status` names `up --recreate --agent-upgrade`

#### Scenario: Explicit upgrade
- **WHEN** that sandbox is brought up with `up --recreate --agent-upgrade`
- **THEN** `up` prints the changed artifacts, hosts and auth, then runs and records the newly resolved recipe

#### Scenario: Adopting a default that does not exist
- **WHEN** the user configuration has no `[agent]` and `up --agent-from-config --recreate` runs
- **THEN** it fails at layer `config` naming `--no-agent`, and the sandbox is unchanged

#### Scenario: Provider untouched
- **WHEN** a sandbox is brought up with and then without an agent
- **THEN** the provider's fingerprint and captured environment are identical in both

#### Scenario: Misplaced table
- **WHEN** a project's `devcroft.toml` contains `[agent]`
- **THEN** loading it fails at layer `config` naming the user configuration file

#### Scenario: Misspelled key
- **WHEN** the user configuration contains `[agent] nmae = "fixture-agent"`
- **THEN** it fails at layer `config` naming the key

### Requirement: Selecting an agent leaves PATH unchanged
Selecting an agent SHALL add no `PATH` entry. For the same project and the
same user configuration apart from `[agent]`, `PATH` inside the sandbox SHALL
be identical with an agent and without one. Until `remove-tooling-layer`
lands, a `[tools]` layer in the user configuration keeps its entries after the
project's in both cases. Once that change lands, `PATH` is the project's
entries, then the POSIX shell's directory, then the base runtime, and that
order is `remove-tooling-layer`'s requirement, not this one's.

#### Scenario: With and without an agent
- **WHEN** the same project is brought up once with `[agent]` configured and once without, with the same `[tools]` configuration both times
- **THEN** `PATH` inside the sandbox is identical in both

#### Scenario: With and without an agent, under a tooling layer
- **WHEN** the user configuration declares a `[tools]` layer, and the same project is brought up once with `[agent]` and once without
- **THEN** both sandboxes have the layer's entries after the project's, and `PATH` is identical in both

### Requirement: Credential command for up
Only the user configuration SHALL accept `[agent.credentials.<recipe>] command`
as a non-empty argument vector. When the host key variable is unset or empty
(`""`), `up` SHALL run this command once with a deadline, without a shell, trim
trailing newline characters, and deliver its value according to the selected
mode. If the command exits non-zero, exceeds the deadline, or produces an empty
value, `up` SHALL fail at layer `config` naming the command entry. `up` and
`up --recreate` SHALL run it during their preflight, before any existing
keeper is stopped, so a failure leaves a working sandbox running. Dry runs
(`policy --render`, `why`), `status`, `doctor` and `agent acp` SHALL NOT
execute it. It SHALL run with `stdin` closed when `up` has no TTY, and with its
working directory set to the user's home, never the checkout. The value SHALL never be logged
or recorded.

#### Scenario: Key command with an unset or empty host variable
- **WHEN** `up` runs from a shell where the key is unset or set to `""`, and the recipe has a configured credential command
- **THEN** the sandbox comes up and the broker uses the command's value, which appears in no log, policy or `Meta`

#### Scenario: Failing command during recreation
- **WHEN** a healthy sandbox is recreated and its credential command times out
- **THEN** `up` fails at layer `config` and the old keeper and its sessions are still running

#### Scenario: Empty or failing credential command refuses startup
- **WHEN** `[agent.credentials.<recipe>] command` exits non-zero or prints only whitespace or newlines
- **THEN** `up` fails at layer `config` naming the command entry without starting the keeper

#### Scenario: Project declares a credential command
- **WHEN** `devcroft.toml` contains an agent credential command
- **THEN** loading it fails at layer `config` naming the user configuration file
