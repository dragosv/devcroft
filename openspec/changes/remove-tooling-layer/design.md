## Context

Read against `dev` at `09eb022`, and rechecked at `98661bd` (the Swift
exclusion), which changes nothing cited here apart from Swift leaving
`tooling::detect_provider`'s markers. Since `validate-before-recreate`
(`09eb022`), the automatic start reads the user configuration the way `up`
does. Before it, the automatic start didn't read it at all.

What the code does today:

- `config::user` parses `[tools] { provider, path }` beside `[credentials]`.
  `path` is required and `provider` is validated, so an empty or malformed
  `[tools]` fails the whole file. `tools` is one of the known sections that an
  unknown table's suggestion is drawn from.
  Readers of the user configuration: `doctor` (`doctor_tools`), `up`
  (`select_tools_layer`), `status` (`print_tools_status`), `why --env`
  (credential attribution, with `unwrap_or(false)` on error) and
  `maybe_auto_up`, which `exec`, `shell`, `proxy` and `ssh` call when the
  sandbox isn't healthy. `down`, `rm` and `logs` never read it, and neither
  does any `fleet` command.
- Since `validate-before-recreate`, a plain `up` on a healthy sandbox reports
  it already up without re-requiring startup credentials, even after the user
  configuration was edited. `up` then prints the recorded layer
  (`print_tools_layer`).
- `ProviderError::ToolsLayer` carries the layer's resolution errors.
- With `add-agent-packages`, `devcroft agent run` materializes the agent's
  object in the shared store, then brings a stopped sandbox up with the user
  configuration.
- `tooling::select` picks `--tools` or `[tools]`, `tooling::resolve` resolves it
  host-side at `up`, and `tooling::compose_path` appends its entries after the
  project's. `Meta.tools` records the path, provider, grants, entries, shadowed
  names, source (`config` or `flag`) and a fingerprint.
- `status` recomputes the wanted layer live for staleness. A resolution error
  prints `tools: unknown — …`.
- `policy::compile` never adds a tools grant. `up` adds `with_tools_grants`, and
  `policy --render` adds it back from `Meta.tools` when it rebuilds the policy
  instead of reading the artifact. `Origin` deserializes `tools:<name>`.
- `cli_up` takes `--name` and `--tools` out, filters `--recreate`, `--yes` and
  `--skip-hooks`, and treats whatever is left as the sandbox name. An unknown
  flag such as `--recreat` becomes a name.
- `config::parse` refuses `[tools]` in `devcroft.toml` with `ToolsInManifest`,
  whose message points at the user configuration and at `up --tools <dir>`.
- Fleet doesn't compose the layer. `src/fleet/` mentions it only in comments.
- PATH today: the project's reachable entries, then the layer's, then the POSIX
  shell's directory, then the runtime (`src/lifecycle/up.rs`).

## Goals / Non-Goals

**Goals:**

- A new generation composes the project's environment, devcroft's runtime and,
  when selected, an agent package started by absolute path. Nothing else.
- A legacy configuration fails loudly where it would build a generation, and
  nowhere else.
- A running legacy generation stays inspectable, attachable and removable.

**Non-Goals:**

- Running host tools by any route (Proposal, "Nothing replaces the layer").
- Moving a layer's tools into a project automatically. Some were agents, some
  are real project dependencies, and some are personal tools that no longer
  belong in a sandbox.
- Implementing or qualifying a microVM backend.

## Decisions

**D1. The refusal lives in one check that only generation-building callers run.**
The user configuration parses `[tools]` as a recognized, removed table and
records that it was present. It reads no key in it: an empty table, unknown
keys and an invalid `provider` all count as present and nothing more. `tools`
leaves the known sections, so a misspelled `[tool]` isn't offered `tools` as a
suggestion. A single `UserConfig::check_new_generation()` returns
`ConfigError::RemovedToolsLayer` (layer `config`, exit code 2) when the table
was present. The callers that would start a generation run it before anything
else: `up`, when it would start one (before teardown for `--recreate`, as
`validate-before-recreate` orders it); `maybe_auto_up`, after the health check;
and `agent run`, before it materializes an object or calls `up`. Two
alternatives are rejected:

- A schema error in `load_user_config`. That would stop `[credentials]` from
  loading everywhere, turn `why --env`'s `unwrap_or(false)` into a silent wrong
  answer, and make `status` fail for an unrelated reason.
- A refusal inside `tooling::select`. That keeps the selection code alive only
  to refuse.

**D2. Which commands refuse.**

| Command | With a legacy `[tools]` |
|---|---|
| `up --recreate`, and `up` on a stopped or missing sandbox | refused at layer `config`, before teardown, provider resolution or state |
| `up` on a healthy sandbox | already up, as `validate-before-recreate` requires, plus the legacy line when the running generation has a layer (D4) |
| `agent run` when the sandbox isn't healthy | refused before it materializes the agent's object or starts `up` |
| `exec`, `shell`, `proxy`, `ssh` on a stopped sandbox | the automatic start is refused the same way |
| the same on a healthy sandbox | attach, unchanged (the health check comes first) |
| the same with `--no-up` | no start, so no configuration read |
| `down`, `rm`, `logs`, every `fleet` command | unchanged (they never read the user configuration) |
| `status`, `policy --render`, `why` | unchanged; `status` shows the legacy line (D4) |
| `doctor` | one `FAIL` line (D5) |

The message names `[tools]` and the file, says the tooling layer was removed,
and names the replacements: select an agent package with `devcroft agent`, or
declare the tool in the project's environment. It never suggests a host path, a
flag or another user-configuration key.

**D3. `up` refuses unknown flags.** After `--tools` is gone, `up --tools=/d` and
`up --tools` would fall into the name position. So `cli_up` refuses any leftover
argument that starts with `-`, at the usage layer with exit code 2, naming the
argument. `--tools` and `--tools=…` get a message that names the removal. The
check runs before the name arguments are counted, and `--tools` takes its
value with it, so `up --tools <dir>` gets the removal message rather than the
usage line. No
valid sandbox name is lost: a name matches `[a-z0-9][a-z0-9-]{0,31}` and never
starts with `-`. This is new behavior beyond deleting the flag. A misspelled
flag (`--recreat`) used to become a sandbox name.

**D4. Legacy generations are read, never resolved.** `Meta.tools` stays an
optional field that a new generation never writes. For a generation that has
one, `status`, and a plain `up` on that healthy sandbox, print `tools: legacy —
<path> (<provider>), on PATH until devcroft up --recreate` once. It resolves nothing, compares no fingerprint and
computes no staleness. `tooling::stale_reason`, the fingerprint and the
`tools: unknown —` line are deleted. `Origin::Tools` stays in display and
deserialization, so an artifact the previous release wrote still renders.
`compile` and `up` never produce it, and `with_tools_grants` stays only on
`policy --render`'s rebuild path for a legacy `Meta`, so render still matches
what that keeper enforces.

**D5. `doctor` fails on a legacy `[tools]`.** `doctor_tools` becomes a
configuration check: no `[tools]` passes silently, and a legacy one prints one
`FAIL` line with the D2 message. It resolves nothing. The review suggested
keeping `doctor` green. That's rejected: `doctor`'s contract is that a
configuration `up` would refuse fails here, with its fix, rather than at the
next `up`. The review's concern was a `FAIL` without a migration message, and
this line is the migration message.

**D6. A new generation's `PATH`.** The project's reachable entries, then the
POSIX shell's directory, then devcroft's runtime. An agent package adds no
entry (`add-agent-packages`). `UpOptions.tools` and `compose_path`'s layer
argument are removed.

**D7. Sequencing and the gate.** The amendments to other changes (task group 1)
land now, so no active change still requires the layer. Implementation (groups
3–5) starts only after `add-agent-packages` tasks 3.2, 3.4 and 3.5 are checked
on the targeted platforms. Those are that change's own acceptance: an agent edits
a file and runs the project's test with the project's tools, OSC 7501 cases
`T01`–`T10` and `T12` pass, and `OSC-05`/`S9` are recorded. The decision lists
six conditions. Each already maps to an `add-agent-packages` requirement, so
there's one gate, not two:

| Decision condition | `add-agent-packages` |
|---|---|
| Install a recipe without an auxiliary environment | proposal; "Agent recipes are owned by devcroft" |
| Edit the workspace and run tests with the project's tools | task 3.5; "Interactive run" |
| The agent's runtime isn't on `PATH` | "Selecting an agent leaves PATH unchanged"; task 3.2 |
| Qualified authentication through the documented route and broker | "Deterministic authentication mode and brokered first recipe" |
| Selection, version, artifact and policy recorded and inspectable | "Interactive agent commands and visibility"; "Agent rules carry their own origin" |
| Recreation doesn't change the agent implicitly | "A selection change on an existing sandbox requires recreate" |

`main` takes nothing without real validation, so this change stays unapplied
and unarchived until the gate passes. Until then `[tools]` remains the path for
a personal agent.

The gate can't require this change's `PATH`, because the layer still works
while the gate runs. So `add-agent-packages` states its `PATH` contract
relative to the same configuration: with and without an agent, under the same
`[tools]` setting, `PATH` is identical. Its task 3.2 tests that once without a
layer and once with one. D6's order, with no layer at all, takes effect with
this change and is tested here (tasks 3.4 and 5.2).

**D8. Fleet: a constraint, not a removal.** Fleet has no tooling integration to
delete. The constraint is that none is added. Fleet reads only `[agent]` from
the user configuration (`add-agent-packages`, "Fleet warns about a selected
agent until it runs recipes") and never `[tools]`, so a legacy `[tools]`
doesn't affect `fleet up`. Until a later change lets fleet launch from a
package, a selected recipe gets one warning and the agents start without it.
That later change, not this one, says how fleet starts an agent from its
package.
`add-linux-agent-fleet`'s composition order, from lowest to highest
precedence, becomes: base runtime, then the project environment, then the
manifest's `env.vars`. On `PATH` that is D6's order, the project's entries
first. The agent comes from its package by absolute path, not from `PATH`.

**D9. `[tools]` in `devcroft.toml` keeps its own refusal.** `ToolsInManifest`
stays, because a reader who writes it probably meant the removed layer. Its
message changes to: the tooling layer was removed; declare the tool in the
project's environment, or select an agent package.

## Risks / Trade-offs

- [A user's personal tools disappear from sandboxes] → Accepted by decision. The
  refusal names both replacements, and nothing is migrated silently.
- [The gate holds the removal for a long time] → The layer keeps working
  meanwhile, and the amendments stop new work from building on it.
- [A misspelled `up` flag now errors] → Intended, and safe for every valid name
  (D3).
- [An old artifact or `Meta` names a removed concept] → D4 keeps both readable
  until the generation is recreated.

## Migration Plan

1. Land task group 1 (amendments) now.
2. After the gate (D7), land code, tests and docs together.
3. Users delete `[tools]`, select an agent package or declare the tool in the
   project, and run `devcroft up --recreate`.
4. Rollback is a revert. A new generation writes no `Meta.tools`, which the
   previous release reads as no layer.
