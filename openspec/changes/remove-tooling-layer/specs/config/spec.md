## ADDED Requirements

### Requirement: The user configuration has no tooling layer
The user configuration SHALL NOT define a tooling layer. A `[tools]` table in
it SHALL still parse as a recognized, removed table in any form (empty, with
unknown keys or with an invalid `provider`), so the rest of the file,
`[credentials]` included, keeps loading for every command. Its keys SHALL NOT
be validated, and `tools` SHALL NOT be offered as the suggestion for an unknown
table. A `[tools]` table in
`devcroft.toml` SHALL be refused at layer `config` with a message that says the
tooling layer was removed and names declaring the tool in the project's
environment, or selecting an agent package, as the replacements.

This requirement supersedes `add-agent-workload`'s "Tooling layer declaration"
requirement.

#### Scenario: Credentials still load beside a legacy table
- **WHEN** the user configuration contains `[tools]` and
  `[credentials] env = ["GH_TOKEN"]`
- **AND** the user runs `devcroft why --env GH_TOKEN`
- **THEN** `why` attributes the variable to `[credentials] env`, as it would
  without `[tools]`

#### Scenario: An empty or malformed legacy table
- **WHEN** the user configuration contains `[tools]` with no keys, or
  `[tools] provider = "swift"` with no `path`
- **THEN** `why --env GH_TOKEN` still attributes the variable to
  `[credentials] env`
- **AND** `devcroft up` on a sandbox that doesn't exist fails with the removal
  message, not with a parse error

#### Scenario: A misspelled table
- **WHEN** the user configuration contains `[tool]`
- **THEN** loading it fails as an unknown key at layer `config`, and the
  suggestion doesn't name `tools`

#### Scenario: A project declares the removed layer
- **WHEN** a project's `devcroft.toml` contains `[tools]`
- **THEN** loading it fails at layer `config` with exit code 2, naming the
  removal and the two replacements
- **AND** the message names neither the user configuration nor `--tools` as a
  place to put the table

### Requirement: A new generation refuses a legacy tooling table
Every command that reads the user configuration to start a new generation
SHALL refuse one that contains `[tools]`, at layer `config` with exit code 2,
before it stops a keeper, materializes an agent object, resolves a provider or
creates or changes state. That covers `up --recreate`, `up` on a stopped or
missing sandbox, `devcroft agent run` when the sandbox isn't healthy, and the
automatic start in `exec`, `shell`, `proxy` and `ssh`. A plain `up` on a
healthy sandbox SHALL report it already up, as `validate-before-recreate`
requires, and SHALL NOT refuse. The message SHALL name the file, say the
tooling layer was removed, and name `devcroft agent` and the project's
environment as the replacements. It SHALL NOT suggest a host path, a flag or
another configuration key. Commands that don't start a generation, and every
`fleet` command, which reads at most `[agent]` from the user configuration and
never `[tools]`, SHALL behave as
they do without the table.

#### Scenario: Plain up
- **WHEN** the user configuration contains `[tools]` and no sandbox exists
- **AND** the user runs `devcroft up`
- **THEN** `up` exits with code 2 at layer `config` with the message, and no
  state is created

#### Scenario: Plain up on a healthy sandbox
- **WHEN** a sandbox is running and the user configuration contains `[tools]`
- **AND** the user runs `devcroft up` without `--recreate`
- **THEN** `up` reports the sandbox as already up and exits 0

#### Scenario: Agent run on a new project
- **WHEN** the user configuration contains `[tools]` and no sandbox exists
- **AND** the user runs `devcroft agent run <recipe>`
- **THEN** it exits with code 2 at layer `config` with the message, before any
  agent object is downloaded or published to the store, and no state is
  created

#### Scenario: Recreate keeps the running sandbox
- **WHEN** a sandbox is running and the user configuration contains `[tools]`
- **AND** the user runs `devcroft up --recreate`
- **THEN** `up` exits with code 2 at layer `config`, and the running keeper and
  its sessions are untouched

#### Scenario: Automatic start on a stopped sandbox
- **WHEN** a sandbox is stopped and the user configuration contains `[tools]`
- **AND** the user runs `devcroft shell`
- **THEN** the automatic start exits with code 2 at layer `config` with the
  message, and no keeper starts

#### Scenario: Attach to a healthy sandbox
- **WHEN** a sandbox is running and the user configuration contains `[tools]`
- **AND** the user runs `devcroft exec -- true`
- **THEN** the command runs in that sandbox

#### Scenario: Teardown
- **WHEN** the user configuration contains `[tools]`
- **THEN** `devcroft down` and `devcroft rm --yes` succeed for any sandbox, with
  and without an explicit name
