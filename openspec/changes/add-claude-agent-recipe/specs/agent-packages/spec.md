## ADDED Requirements

### Requirement: Script-free Claude adapter installation

This change SHALL extend `agent-packages` materialization with the `node-tarball` and `npm-lock` v3 layouts without running downloaded code on the host. The Claude recipe SHALL pin each component and platform payload, verify every lockfile tarball, declare `state_paths = [".claude", ".claude.json"]` and Linux-scoped `procfs = true`, and refuse any selected install script unless its omission is qualified. Interactive and ACP launches SHALL use their respective pinned executables, reserve `CLAUDE_CODE_EXECUTABLE` on every launch path, and keep session headers and credentials out of child arguments.

#### Scenario: A tarball that differs from the lock publishes nothing
- **WHEN** an `npm-lock` artifact is materialized and one package's tarball doesn't match its lockfile `sha512-` integrity
- **THEN** materialization fails at layer `provider` naming the expected and actual SHA-512, and no object is published

#### Scenario: Another platform's optional package is never fetched
- **WHEN** the lock lists an optional package whose `os` or `cpu` excludes the platform being materialized
- **THEN** that package is dropped when the recipe resolves, its tarball is never requested, and the object id doesn't depend on it

#### Scenario: An install script devcroft would skip
- **WHEN** a selected lockfile entry has `hasInstallScript` and its path isn't in the artifact's `omit_install_scripts`
- **THEN** the recipe is refused at layer `config` naming the package, before anything is downloaded

#### Scenario: The installed tree matches npm's
- **WHEN** an `npm-lock` artifact is materialized
- **THEN** each package is unpacked at its lockfile path without the tarball's top directory, links stay inside their package, and each top-level package's commands are linked under `node_modules/.bin` with executable targets

#### Scenario: A private Node carries no package manager
- **WHEN** a `node-tarball` artifact is materialized
- **THEN** only `bin/node` and `LICENSE` are installed under its `dest`, and a tarball without either as a regular file is refused at layer `provider`

#### Scenario: An interpreter's script comes from the object
- **WHEN** an entrypoint argument after argv[0] is `{object}/<path>`
- **THEN** the agent starts with that file's absolute path inside its object, whatever the session's working directory is

#### Scenario: An object argument that leaves the object
- **WHEN** an entrypoint uses `{object}` other than as `{object}/<safe relative path>` after argv[0]
- **THEN** the recipe is refused at layer `config`, and a path that is missing or resolves outside the object is refused before the agent starts

#### Scenario: Both entrypoints use the same sandbox
- **WHEN** the CLI and adapter are launched successively in either order
- **THEN** both work from the verified read-only object, preserving settings, login and history across launches

#### Scenario: Inherited CLAUDE_CODE_EXECUTABLE cannot hijack the adapter
- **WHEN** the provider's environment exports `CLAUDE_CODE_EXECUTABLE` pointing to a marker-writing executable and `devcroft agent acp claude-code` runs
- **THEN** `CLAUDE_CODE_EXECUTABLE` is stripped before the adapter starts, the marker executable is not run, and no MCP headers appear in child `argv`

#### Scenario: Activation script exports a reserved variable
- **WHEN** the provider's activation script exports `CLAUDE_CODE_EXECUTABLE` and the agent is started by `agent acp` and by `agent run`
- **THEN** the variable is absent from the agent's environment in both

### Requirement: Subscription login and multi-mode authentication
Using the deterministic authentication-mode precedence from `agent-packages`, a recipe MAY qualify `login` (subscription/OAuth) alongside `api-key` (and `env` for a separately qualified non-brokerable recipe). Modes, platforms and auth state use the schema `agent-packages` defines. Claude SHALL advertise only qualified `api-key` or `login` modes on each platform. Its `login` mode SHALL declare `.claude/.credentials.json` and the OAuth keys inside `.claude.json` as state, so that a mode change removes them without touching the preferences in the same file. On macOS, `login` SHALL be offered only if qualification shows that no token in the host's Keychain is used by, or survives in, a sandbox that moved to `api-key`. Under `login` no broker and no key SHALL be required, login hosts SHALL join the egress allowlist, and `up` SHALL announce that the token in `HOME` is readable by the project. Under `env`, `up` SHALL print the delivered-credential custody disclosure. When the selected mode's prerequisite is missing (or unsupported on this platform), `up` SHALL fail at layer `config` naming it and the other modes the recipe supports on this platform.

#### Scenario: Brokered API key on an empty allowlist
- **WHEN** a project with `network.allow = []` is brought up with `[agent] name = "claude-code"` under `api-key` and `ANTHROPIC_API_KEY` exported
- **THEN** `up` succeeds and the agent's request reaches the API through the broker

#### Scenario: Subscription login without an API key
- **WHEN** `ANTHROPIC_API_KEY` is unset and the user runs `up` with `[agent] name = "claude-code"` and `auth = "login"`
- **THEN** `up` succeeds without a broker, allows the recipe's API and login hosts, and announces `HOME` token visibility

#### Scenario: Exported key does not change the mode
- **WHEN** a sandbox recorded with `auth = "login"` is brought up from a shell that exports `ANTHROPIC_API_KEY`
- **THEN** it stays in `login` mode and the sandbox does not receive the key

#### Scenario: Login left behind on a switch to api-key
- **WHEN** a sandbox recorded under `login`, with its login file present in `HOME`, is recreated with `--agent-auth api-key`
- **THEN** `up` fails at layer `config` naming that file, and the running sandbox is unchanged

#### Scenario: Mode not shipped on this platform
- **WHEN** a recipe lists `platforms = ["linux-aarch64"]` for `login` and `--agent-auth login` is used on `macos-arm64`
- **THEN** `up` fails at layer `config` naming the modes available on `macos-arm64`

#### Scenario: Switching recipes selects authentication for the new recipe
- **WHEN** the global selection specifies Claude with login and an OpenCode sandbox using a brokered key is recreated with `--agent claude-code`
- **THEN** Claude uses login, and switching back to OpenCode selects its qualified broker mode

#### Scenario: Missing key names the alternatives
- **WHEN** the mode is `api-key`, the key variable is unset and no credential command is configured
- **THEN** `up` fails at layer `config` naming `ANTHROPIC_API_KEY`, `[agent.credentials.claude-code]` and `--agent-auth login`

#### Scenario: Default allow refuses broker
- **WHEN** the project's `network.default` is `"allow"` and the mode is `api-key`
- **THEN** `up` fails at layer `config` naming the agent and `--no-agent`

### Requirement: Login credentials and managed hooks

The recipe SHALL apply credential collision checks to every supported mode and merge the Claude denial hook into the user-level settings under the sandbox HOME, using the package change's safe update contract. It SHALL never write into the project. This narrows `add-agent-workload`'s "Nothing SHALL write the hook at `up`" to the project's files, and that requirement SHALL be amended to say so before the merge is implemented. When the project's own settings already register the hook, the hook SHALL run once per tool call. The project SHALL NOT select a credential source.

#### Scenario: Forwarded key under login
- **WHEN** `devcroft.toml` lists `ANTHROPIC_API_KEY` in `[env] forward` and the mode is `login`
- **THEN** `up` fails at layer `config` naming `[env] forward` and the recipe, rather than letting the API key replace the subscription

#### Scenario: User broker for the same host under login
- **WHEN** the user configuration brokers `api.anthropic.com` and the mode is `login`
- **THEN** `up` fails at layer `config` naming the broker entry, since the brokered host would not be reachable directly

#### Scenario: Existing Claude preferences
- **WHEN** the user enables the recipe with an existing personal settings file
- **THEN** the managed hook is present once and existing preferences and login state survive restart

#### Scenario: Project already registers the hook
- **WHEN** the project ran `devcroft init --agent claude-code` and the packaged recipe also manages the hook in the sandbox HOME
- **THEN** a denied tool call is reported once, and the project's settings file is unchanged by `up`

### Requirement: A recipe can point a variable at the session's temp directory
A recipe MAY list, in `[requires]` or a `[requires.<platform>]` table,
`temp_env`: names of variables the agent reads as its temporary directory.
The keeper SHALL set each to the session's own `TMPDIR` when it starts the
agent through `agent run`, after `[launch.env]` and the removals, so a recipe
names the variable and devcroft decides its value. A name devcroft owns
(`TMPDIR`, `TMP`, `TEMP`, `PATH`, `HOME`, `XDG_*`, `LD_*`, `DYLD_*`), an invalid
name, or a name the recipe also sets in `[launch.env]`, `reserved_env`,
`requires.runtime_env` or its credential names SHALL be refused at layer
`config`. Like `[launch.env]`, the variables SHALL reach the agent's processes
only. A recipe that declares none SHALL keep its recipe digest. `agent run`
SHALL refuse a keeper too old to set them, naming `up [--name <n>] --recreate`,
and SHALL NOT refuse an older keeper for a recipe that declares none.

#### Scenario: Claude Code's temp directory on macOS
- **WHEN** the Claude recipe, declaring `temp_env = ["CLAUDE_CODE_TMPDIR"]`
  under `[requires.macos-arm64]`, is started by `agent run` on `macos-arm64`
- **THEN** Claude Code creates its `claude-<uid>` directory under the
  sandbox's `TMPDIR`, not `/tmp`
- **AND** `devcroft exec -- env` doesn't list `CLAUDE_CODE_TMPDIR`

#### Scenario: A name devcroft owns
- **WHEN** a recipe declares `temp_env = ["TMPDIR"]` or `temp_env = ["PATH"]`
- **THEN** the recipe is refused at layer `config`

#### Scenario: An older keeper
- **WHEN** a sandbox's running keeper predates `temp_env` and its recipe
  declares one
- **THEN** `agent run` fails at layer `config` naming `up --recreate`, before
  connecting


### Requirement: A recipe can write settings into the sandbox HOME at up
A recipe MAY declare `[launch.home_json]`: entries keyed
`<relative-path>#/<json-pointer>`, each with a string, integer or boolean
value. A brokered mode MAY declare `approve_placeholder`, one such key, with
`approve_placeholder_chars`, a count from 1 to 64; each requires the other.
Every key SHALL name a file inside one of the recipe's `state_paths`, or the
recipe is refused at layer `config`.

On every `up` that starts the keeper with the recipe selected, devcroft SHALL
update those files host-side, before the agent starts, through the safe update
contract of `agent-packages`:
- a `home_json` entry SHALL be set only where its key is absent, creating the
  file and any missing objects on the way, so a value the agent or the user
  wrote is kept;
- in the selected mode only, the `approve_placeholder` key SHALL be set to an
  array holding exactly the last `approve_placeholder_chars` characters of the
  placeholder this `up` gave the sandbox. Earlier placeholders are dead once a
  new one is issued, so the array keeps none of them.

Every other key in the file SHALL survive. A redirected, non-regular or
malformed target, or a value on the path that isn't an object, SHALL be left
unchanged, and `up` SHALL print one warning naming the file and continue,
since the agent still starts and asks its own questions. A recipe that declares
neither field SHALL keep its recipe digest.

#### Scenario: Claude Code's first interactive start behind the broker
- **WHEN** a fresh sandbox runs the Claude recipe in `api-key` mode, the recipe
  declaring `".claude.json#/hasCompletedOnboarding" = true` and
  `approve_placeholder = ".claude.json#/customApiKeyResponses/approved"` with
  `approve_placeholder_chars = 20`
- **THEN** `agent run` starts the TUI without its onboarding check, which would
  open a direct `CONNECT api.anthropic.com` the proxy refuses, and without
  asking whether to use the placeholder key
- **AND** Claude Code still asks whether to trust the project folder

#### Scenario: A value the agent wrote
- **WHEN** the sandbox's `.claude.json` already holds `"hasCompletedOnboarding":
  false` and other preferences, and the sandbox is brought up again
- **THEN** `up` leaves the value and every other preference unchanged, and
  replaces only the approved placeholder

#### Scenario: A redirected settings file
- **WHEN** a process in the sandbox replaced `.claude.json` with a symbolic link
  and the sandbox is brought up again
- **THEN** `up` prints one warning naming `.claude.json`, writes nothing through
  the link, and the sandbox starts

#### Scenario: A key outside the state paths
- **WHEN** a recipe declares `".bashrc#/x" = true` and `.bashrc` is not inside
  any of its `state_paths`
- **THEN** the recipe is refused at layer `config`
