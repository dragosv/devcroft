## ADDED Requirements

### Requirement: A recipe can point a variable at the environment's bash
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

#### Scenario: Claude Code in a project with bash
- **WHEN** a pixi project that installs `bash` starts the `claude-code` recipe
  through `agent run` on `macos-arm64`
- **THEN** its Bash tool runs a command with that `bash`, and returns the
  command's output and exit status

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

### Requirement: The agent's bash comes from the project's environment
For a recipe that declares `shell_env`, `up` SHALL resolve one `bash`, host-side
and once, in this order: a `bash` on the environment's captured `PATH` inside a
declared grant; a `bash` in the closure store entry the session's shell was
taken from. The path given to the agent SHALL end in `bash`. Neither a host
shell nor devcroft's runtime shell SHALL be chosen. `up` SHALL record the path,
and every launch of the agent SHALL use that record.

#### Scenario: The environment has a bash
- **WHEN** the environment's `PATH` has a `bash` inside a declared grant
- **THEN** the agent gets that `bash`

#### Scenario: Only the closure has a bash
- **WHEN** a flox environment puts no shell on `PATH` and the session's shell
  comes from the closure's requisites
- **THEN** the agent gets the `bash` of the same store entry

### Requirement: An agent without a bash is refused at up
When a selected recipe declares `shell_env` and no `bash` resolves, `up` SHALL
fail at layer `provider` with exit code 3, before it writes the sandbox's record
or starts a keeper. The error SHALL name the recipe, the missing `bash`, the
remedy of adding `bash` to the project's environment, and `--no-agent`. `up`
SHALL NOT continue with a warning. A sandbox without such an agent SHALL NOT be
affected.

#### Scenario: No bash in the project
- **WHEN** `up` selects the `claude-code` recipe on `macos-arm64` in a project
  whose environment and closure have no `bash`
- **THEN** it exits with 3, and the error names `claude-code`, `bash` and
  `--no-agent`
- **AND** no keeper runs, and a first `up` leaves no record of a sandbox

#### Scenario: Only the host has a bash
- **WHEN** the environment's `PATH` ends with the host's directories, and
  `bash` exists only there
- **THEN** `up` refuses the same way, and no host path is granted

#### Scenario: The same project without the agent
- **WHEN** that project runs `up --no-agent`
- **THEN** the sandbox comes up, with devcroft's own shell as its `sh`

#### Scenario: A recreation that loses the bash
- **WHEN** `up --recreate` runs on a running sandbox whose project no longer has
  a `bash`
- **THEN** it fails the same way, and says that the sandbox is now down and that
  its previous state is still recorded
