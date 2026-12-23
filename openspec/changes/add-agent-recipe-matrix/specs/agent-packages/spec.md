## ADDED Requirements

### Requirement: Every packageable measured agent ships a recipe and a row
The embedded catalog SHALL include a recipe for Codex, Crush, Copilot CLI,
Amp, Cursor agent and Qwen Code on `macos-arm64`, each pinned to a vendor
release, and the qualification record SHALL carry one row per recipe for
`agent run` with its default auth mode. Every mandatory probe on such a row
SHALL record what was measured on the named host, `skipped` for a probe that
host can't run, or `unknown` where no measurement can decide it. A row with
a probe that isn't `pass` SHALL leave its recipe unqualified, so `up` refuses
the embedded recipe while `agent run` from a user copy still starts it.

#### Scenario: A new recipe is listed and refused until qualified
- **WHEN** the user runs `agent list` on `macos-arm64`
- **THEN** `codex`, `crush`, `copilot`, `amp`, `cursor-agent` and `qwen-code`
  are listed with `unqualified on macos-arm64`, each naming its non-passing
  probes, and `up` with one of them selected fails at layer `config`

#### Scenario: A user copy runs
- **WHEN** a copy of one of these recipes is in the user's recipe directory
  and the user runs `agent run <recipe>` with a dummy key
- **THEN** the agent starts from its read-only object and its first model
  request reaches the broker, or, for Cursor, its vendor's host

### Requirement: Artifact integrity passes only against a published digest
A row's `artifact-integrity` probe SHALL be `pass` only when the recipe's
SHA-256 matches a digest the vendor publishes for that artifact: a release
asset digest or checksum file, the npm registry's `integrity` checked on the
same tarball, or nodejs.org's `SHASUMS256.txt`. When the vendor publishes no
digest, the probe SHALL be `unknown`, with a note saying the SHA-256 was
pinned at first download.

#### Scenario: No published digest
- **WHEN** the Cursor agent's `agent-cli-package.tar.gz` is pinned
- **THEN** its row's `artifact-integrity` is `unknown`, naming the missing
  published digest, and the row is unqualified

### Requirement: A recipe can pass its broker endpoint as an argument
A recipe's `[auth.<mode>.broker]` MAY declare `endpoint_args`, a list of
arguments at least one of which contains `{endpoint}`. `agent run` SHALL
append them to the entrypoint's arguments, before the user's own, with each
`{endpoint}` replaced by the URL the sandbox holds under the broker's
`endpoint_env`. The list SHALL feed `recipe_digest` only when declared. An
empty list, a list without `{endpoint}`, or an empty argument SHALL be
refused at layer `config`; a sandbox that records no broker for that
`endpoint_env` SHALL make `agent run` fail at layer `config`, naming it.

#### Scenario: Codex takes its endpoint as a flag
- **WHEN** the `codex` recipe declares `endpoint_args` that select a custom
  provider, including
  `"-c", "model_providers.devcroft-broker.base_url=\"{endpoint}/v1\""`, and
  the user runs `agent run codex -- exec "say ok"`
- **THEN** Codex starts with
  `-c model_providers.devcroft-broker.base_url="http://127.0.0.1:<port>/broker<n>/v1"`
  among those arguments, before `exec "say ok"`, and its first model request
  reaches the broker

#### Scenario: A recipe without it
- **WHEN** a recipe's broker declares no `endpoint_args`
- **THEN** its `recipe_digest` is the one it had before the field existed

### Requirement: A recipe can pass literal arguments at launch
A recipe MAY declare `[launch] args`, a list of literal arguments. `agent run`
SHALL put them after the interactive entrypoint's own arguments, before the
broker's `endpoint_args` and the user's arguments, in the order declared, so
an argument the user gives later can override one the recipe sets. The list
SHALL feed `recipe_digest` only when it is non-empty. An empty argument, an
argument containing NUL, and an argument containing `{endpoint}` (a broker
endpoint goes in `endpoint_args`) SHALL be refused at layer `config`. A `Meta`
recorded before the field SHALL read as declaring none.

#### Scenario: Codex runs with its own sandbox off
- **WHEN** the `codex` recipe declares
  `args = ["-c", "sandbox_mode=\"danger-full-access\"", "-c", "analytics.enabled=false"]`
  and the user runs `agent run codex -- exec "say ok"`
- **THEN** Codex starts with those arguments, then the broker's
  `endpoint_args` with the broker URL in place of `{endpoint}`, then
  `exec "say ok"`

#### Scenario: The user overrides a recipe argument
- **WHEN** the user runs `agent run codex -- -c sandbox_mode="read-only" exec "say ok"`
- **THEN** the user's `-c` comes after the recipe's, and Codex applies the
  later value

#### Scenario: An endpoint in the wrong field
- **WHEN** a recipe declares `[launch] args = ["--url={endpoint}"]`
- **THEN** the recipe is refused at layer `config`, naming `endpoint_args`

#### Scenario: A recipe without it
- **WHEN** a recipe declares no `[launch] args`, or an empty list
- **THEN** its `recipe_digest` is the one it had before the field existed
