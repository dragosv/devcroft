## ADDED Requirements

### Requirement: A recipe can point a variable at a bash-compatible shell
A recipe MAY list `shell_env` in a macOS `[requires.<platform>]` table: names of
variables the agent reads as the path of its shell. devcroft SHALL decide the
value, and SHALL set each name when it starts the agent, after `[launch.env]`
and the removals. The variables SHALL reach the agent's processes only, and
`policy --render` SHALL show them. The following SHALL be refused at layer
`config`: `shell_env` outside a macOS platform table; an invalid name; a name
devcroft owns (`SHELL`, `ENV`, `BASH_ENV`, `TMPDIR`, `TMP`, `TEMP`, `PATH`,
`HOME`, `DEVCROFT_*`, `XDG_*`, `LD_*`, `DYLD_*`); and a name the recipe also uses
in `[launch.env]`, `reserved_env`, `requires.runtime_env`, `requires.temp_env` or
its credential names. A recipe that declares none SHALL keep its recipe digest.

#### Scenario: Claude Code in a project without bash
- **WHEN** a project whose environment and closure have no `bash` starts the
  `claude-code` recipe through `agent run` on `macos-arm64`
- **THEN** its Bash tool runs a command and returns that command's output and
  exit status

#### Scenario: The variable stays with the agent
- **WHEN** `devcroft exec -- env` runs in that sandbox
- **THEN** it doesn't list `CLAUDE_CODE_SHELL`

#### Scenario: The project's environment exports the variable
- **WHEN** the project's environment exports `CLAUDE_CODE_SHELL=/usr/bin/zsh`
- **THEN** the agent gets the path devcroft resolved

#### Scenario: A name devcroft owns
- **WHEN** a recipe declares `shell_env = ["SHELL"]` or `shell_env = ["PATH"]`
- **THEN** the recipe is refused at layer `config`

#### Scenario: A recipe without the field
- **WHEN** a recipe that doesn't declare `shell_env` is loaded
- **THEN** its recipe digest is the one it had before the field existed

### Requirement: The agent's shell is the environment's bash first
For a recipe that declares `shell_env`, `up` SHALL resolve one shell, host-side
and once, in this order: a `bash` on the environment's captured `PATH` inside a
declared grant; a `bash` in the closure store entry the session's shell was
taken from; devcroft's private `bash` link. The path given to the agent SHALL end
in `bash`. A host shell SHALL NOT be chosen or granted. `up` SHALL record the path
and its source, and every launch of the agent SHALL use that record.

#### Scenario: The environment has a bash
- **WHEN** a pixi project that installs `bash` selects the `claude-code` recipe
- **THEN** the agent's Bash tool runs that `bash`
- **AND** the sandbox has no private link

#### Scenario: Only the closure has a bash
- **WHEN** a flox environment puts no shell on `PATH` and the session's shell
  comes from the closure's requisites
- **THEN** the agent gets the `bash` of the same store entry

#### Scenario: Only the host has a bash
- **WHEN** the environment's `PATH` ends with the host's directories, and
  `bash` exists only there
- **THEN** the agent gets devcroft's link, and no host path is granted for it

### Requirement: An agent on devcroft's own shell is disclosed
When the agent's shell is devcroft's private link, `up` SHALL print exactly one
line that names the agent, what doesn't work in that shell, and the remedy of
adding `bash` to the environment. `status` SHALL show the same. When the
session's `sh` is the runtime shell too, one line SHALL cover both.

#### Scenario: A project with no shell at all
- **WHEN** `up` starts a sandbox with the `claude-code` recipe, and neither
  `sh` nor `bash` comes from the environment or its closure
- **THEN** one line covers the session's shell and the agent's

#### Scenario: A project with a bash
- **WHEN** the agent's shell comes from the environment
- **THEN** `up` prints no such line
