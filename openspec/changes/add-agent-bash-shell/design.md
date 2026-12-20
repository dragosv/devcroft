## Context

A session's shell is the environment's, else one from the closure's
requisites, else the runtime's `sh`, which is brush
(`embed-brush-runtime` D2). The runtime shell already answers to the name
`bash`, with posix mode off, but only in a confined installer's runtime
(`add-confined-materialization`). Sessions have no such name by design.

Measured 2026-12-19 on macOS 27.3 arm64 (Seatbelt, a `test-support` build)
with Claude Code 2.1.332 (SHA-256 `5b8214f8…700f`), through `agent run`
against `fake-llm`. Its Bash tool ran a literal `/bin/sh -c`, a write to
`/tmp` and a `#!/bin/sh` script:

| Signature | Shell the agent could find | Bash tool | The three probes |
|---|---|---|---|
| vendor's | none | `No suitable shell found` | not reached |
| ad-hoc | none | `No suitable shell found` | not reached |
| vendor's | `bash` on the environment's `PATH` | ran | `EPERM` |
| ad-hoc | `bash` on the environment's `PATH` | ran | worked |
| ad-hoc | `CLAUDE_CODE_SHELL` naming a `bash` link | ran | worked |

In the second row the exec log shows `/bin/zsh --version` and
`/bin/bash --version`, and then the error. Every `bash` in that table was
devcroft's own shell under that name, not GNU bash.

Those commands were simple ones. The longer list in
[the measurement](#measured-the-runtime-shell-as-claude-codes-bash-tool-2026-12-19)
is what decided this design.

## Goals / Non-Goals

**Goals:**

- The Claude Code recipe's Bash tool works wherever `up` accepts the agent.
- A project without `bash` learns that at `up`, with the remedy, not from the
  agent's first command.
- A closure's `bash` that isn't on `PATH` (flox) is found.

**Non-Goals:**

- Running an agent in a project without `bash`.
- Serving `bash` to scripts, `PATH` lookups or `/bin/bash`.
- Fixing brush. Fixes go upstream.
- `zsh`. Claude Code accepts one, but no run here used it.
- Linux. The recipe pins no Linux payload yet
  (`add-claude-agent-recipe` 1.1).
- Restoring the redirect library without re-signing
  (`CLAUDE_CODE_SHELL_PREFIX`). It needs a shell too, so this comes first.

## Decisions

### D1. The recipe names a variable, and `up` chooses its value

`shell_env` follows `temp_env`: a closed vocabulary where the recipe asks and
devcroft answers. `[launch.env]` can't do it, because it holds literals and
the path differs per sandbox. It also would let a recipe name any executable.

Declaring the field also says that the agent needs a `bash`. There's no second
"required" field, because no measured agent wants the path but can do without.

The name check is `temp_env`'s, plus `SHELL`, `ENV` and `BASH_ENV`. `SHELL` is
the session's shell, and devcroft sets it. The field is accepted only in a
macOS platform table, because only macOS is measured.

### D2. Resolution order: environment, then closure

Resolved host-side at `up`:

1. `bash` on the environment's captured `PATH`, inside a declared grant. The
   rule is the one `src/shell.rs` applies to `sh`, so a host `bash` is never
   chosen.
2. `bin/bash` in the store entry the session's `sh` came from, when that was a
   closure requisite. flox puts no shell on `PATH`, but its closure has one.
   That entry is granted already.

The recorded path's last component is `bash` in both cases, because the agent
checks the name. Where canonicalizing would lose it (a multicall binary), the
path inside the grant is kept.

The path goes into `Meta`. `agent run` and `agent acp` put it in the request's
environment after `[launch.env]`. The keeper needs nothing new, unlike
`temp_env`, whose value only the keeper knows. A value the project's
environment exports under that name is replaced.

### D3. devcroft's shell is never the agent's `bash`

The first design ended D2 with a third step: a private link named `bash` to the
runtime shell, outside `PATH` and the runtime directory. It was conditional on a
qualification. The pinned Claude Code would run what its Bash tool does: the
shell snapshot, `cd` carried between calls, functions, arrays, `[[ ]]`,
heredocs, `pipefail` and exit codes, a background command, a timeout that kills
the process tree, and an interrupted command, with a GNU bash as the control. A
failure that loses output, reports a wrong exit status, hangs or leaves a
process behind was blocking.

It failed on 2026-12-19
([measured](#measured-the-runtime-shell-as-claude-codes-bash-tool-2026-12-19)).
The defects are silent: an agent that runs its tests in the background would
read a failure as a pass. A notice at `up` doesn't reach the model that reads
the exit status. So the owner chose to refuse instead.

This also keeps `embed-brush-runtime` D6 whole: the runtime shell never answers
to `bash` in a session.

It can be reopened when a `brush-core` release passes the blocking cases.

### D4. Refuse at `up`, at layer `provider`

The environment lacks something the agent needs, so the layer is `provider` and
the exit code is 3. The message has this content:

```text
provider: agent `claude-code` needs `bash`, and this project's environment has none;
add `bash` to it (pixi: `pixi add bash`), or pass `--no-agent`
```

The check sits beside the `requires.runtime_env` one, which also needs the
resolved environment, and before `up` creates the state directory. So a first
`up` leaves no record and no keeper. For mise and pixi the confined installer has
already written its log there, as it does before any provider failure.

With `--recreate`, the provider resolves after the old keeper has stopped
(`validate-before-recreate`). The refusal then leaves the sandbox down, like any
provider failure, and `up` already says so. Checking earlier would mean resolving
the environment twice.

### Alternatives considered

- **A private `bash` link to devcroft's shell.** D3.
- **`bash` in the session's runtime directory, or `/bin/bash` in the
  namespace.** Both serve `bash` by name with brush, which the `base-runtime`
  spec forbids, and both have D3's defects.
- **A warning instead of a refusal.** The agent would start and fail at its
  first command, as it does today.
- **A pinned GNU bash as devcroft's artifact.** It would work in every
  project. It adds a GPL binary to build, pin and update per platform, so it
  needs its own change. This one doesn't prevent it: it would become step 3 of
  D2.
- **`CLAUDE_CODE_SHELL` naming the runtime's `sh`.** Not measured. A `SHELL`
  ending in `/sh` was passed over, posix mode would reject bash syntax, and
  D3's defects remain.

## Measured: the runtime shell as Claude Code's Bash tool (2026-12-19)

macOS 27.3 arm64, Seatbelt, a `test-support` build, Claude Code 2.1.332
re-signed ad-hoc, through `agent run -- -p` against `fake-llm`, with a
temporary test that isn't committed. `CLAUDE_CODE_SHELL` named a `bash` link to
the runtime shell (`brush-core` 0.6.0) or, as the control, nixpkgs' GNU bash
5.3p20. The control came from an existing store path; the Nix daemon was down.
Each command's output and exit status was read from its `tool_result`.

**Blocking.** Each is silent or hangs, and GNU bash gets each right:

| Command | Runtime shell | GNU bash |
|---|---|---|
| `sh -c 'exit 7' & wait $!; echo $?` | `0` | `7` |
| `false & pid=$!; if wait $pid; …` | takes the success branch | takes the failure branch |
| three jobs, one failing, PIDs collected from `$!` | 0 PIDs, 0 failures | 3 PIDs, 1 failure |
| `… & pid=$!; kill $pid; wait $pid` | `kill: invalid usage`, then hangs until the tool's timeout | killed, `143` |
| `… & echo $! > srv.pid` | an empty file | the PID |
| `(sleep 2; echo x > f) & echo started` | the file is never written (0 of 60 outside a sandbox) | written (60 of 60) |

The cause of the first five is the published one: `$!` is empty, so
`wait $!` waits for everything and returns 0. The last wasn't known: a
background subshell ends with the shell. `brush-core` 0.6.0 is the newest
release, so no upgrade fixes this today.

**Not blocking, but different:**

- `${#s}` counts bytes, not characters (`ăîș` is 6), under `en_US.UTF-8` too.
- With `globstar`, `w/**/*.rs` matched one of three files, with no error.
- `declare -n` is accepted and ignored.
- `wait -n` and `printf '%(%Y)T'` fail with an error. An `extglob` pattern
  in `${f%…}` was a syntax error through the tool, which wraps each command.
  It works in the shell on its own.
- An `EXIT` trap in a subshell and a `TERM` trap don't run. Both were known.

**The same on both shells:** `cd` carried between calls, arrays, `[[ =~ ]]`,
arithmetic, heredocs and the quoted commit-message form, functions,
`pipefail` and `PIPESTATUS`, the exit statuses of failed, missing and unparsable
commands, large output, closed standard input, `export -f` and `ERR` traps.
A timeout left no process behind, including a grandchild and a busy loop, and
neither did Ctrl-C during a foreground or a background command. Background
commands through the tool's own `run_in_background` reported their exit status.

**Open.** In one run, `nohup sleep … &` was gone after the agent was killed,
where the control's survived. It survived in the next run, and 60 of 60
`nohup` jobs ran outside a sandbox. Not explained. Interrupting from the
terminal UI (Esc) wasn't measured.

**Seen with GNU bash, outside this change:** `< <(…)` and `cat <(…)` fail
with `/dev/fd/63: Operation not permitted`, and nixpkgs' bash prints
`/etc/bashrc: Operation not permitted` on every call.

## Measured: the implementation in pixi and flox projects (2026-12-19)

macOS 27.3 arm64, Seatbelt, a `test-support` build, pixi 0.84.2, the generated
`claude-code` 2.1.332 recipe as a user copy (`up` refuses the embedded one while
it's unqualified), `agent run -- -p` against `fake-llm`:

- **Without `bash`**: `up` exited with 3 and D4's message. `up --no-agent` then
  brought the same project up.
- **With conda-forge's `bash`**: the Bash tool ran bash 5.3.0 from the
  environment. `sh -c 'exit 7' & wait $!` reported 7, a command that exits 3
  reported 3, a background subshell wrote its file, and a literal `/bin/sh -c`
  ran. `policy --render` showed the path, and `exec -- env` didn't list the
  variable.

The same build and host with flox 1.14.1, in a copy of `flox-clap-sample`, whose
environment puts no shell on `PATH`: `up` recorded `bash-interactive` 5.3p9 from
the closure, the entry the session's `sh` came from. The Bash tool ran it, with
the same results as pixi's. Every call also printed
`/etc/bashrc: Operation not permitted`, which nixpkgs' bash reads and the policy
denies.

## Risks / Trade-offs

- [A mise project has no measured way to add `bash`, so it can't use the recipe
  on macOS] → Published in `docs/known-gaps.md`. A pinned bash is the way out if
  the demand is there.
- [A project that came up before is refused after `up --recreate`] → The error
  names the remedy and `--no-agent`. The agent couldn't run a command there.
  Only a user copy of the recipe can have come up: the embedded one is
  unqualified.
- [An environment with `zsh` and no `bash` is refused, though Claude Code might
  have used the `zsh`] → Accepted until it's measured.
- [Claude Code changes how it finds a shell] → The variable is part of the
  recipe, and each new version is measured before it's qualified.
- [`CLAUDE_CODE_SHELL` is the vendor's variable, and its behavior is known only
  from measurement] → The end-to-end check with a flox closure's `bash`, which
  isn't on `PATH`, becomes part of the recipe's evidence.

## Migration Plan

The recorded recipe governs an existing sandbox, so nothing changes until
`up --recreate`. Reverting removes the field from the recipe.

## Open Questions

- Do the other macOS recipes (Codex, Crush, Amp, Copilot) need a `bash`? Not
  measured. `shell_env` is general, but each recipe needs its own evidence.
