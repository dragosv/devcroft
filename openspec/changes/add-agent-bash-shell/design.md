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

Two facts limit what this shows. The commands were simple ones. And brush has
known defects (`docs/known-gaps.md`): signal traps, an `EXIT` trap in a
subshell, `$!`, `wait PID`, `kill PID`.

## Goals / Non-Goals

**Goals:**

- The Claude Code recipe's Bash tool works in a project without `bash`.
- A `bash` from the environment or its closure always comes first.
- The fallback is visible, and nothing else in the sandbox sees it.

**Non-Goals:**

- Serving `bash` to scripts, `PATH` lookups or `/bin/bash`.
- Fixing brush. Fixes go upstream.
- Linux. The recipe pins no Linux payload yet
  (`add-claude-agent-recipe` 1.1).
- Restoring the redirect library without re-signing
  (`CLAUDE_CODE_SHELL_PREFIX`). It needs a shell too, so this comes first.

## Decisions

### D1. The recipe names a variable, and `up` chooses its value

`shell_env` follows `temp_env`: a closed vocabulary where the recipe asks and
devcroft answers. `[launch.env]` can't do it, because it holds literals and
the path differs per sandbox. It also would let a recipe name any executable.

The name check is `temp_env`'s, plus `SHELL`, `ENV` and `BASH_ENV`. `SHELL` is
the session's shell, and devcroft sets it. The field is accepted only in a
macOS platform table, because only macOS is measured.

### D2. Resolution order: environment, closure, devcroft's

Resolved host-side at `up`, with the session's shell:

1. `bash` on the environment's captured `PATH`, inside a declared grant. The
   rule is the one `src/shell.rs` applies to `sh`, so a host `bash` is never
   chosen.
2. `bin/bash` in the store entry the session's `sh` came from, when that was a
   closure requisite. flox puts no shell on `PATH`, but its closure has one.
3. devcroft's link (D3).

The recorded path's last component is `bash` in every case, because the agent
checks the name. Where canonicalizing would lose it (a multicall binary), the
path inside the grant is kept.

The path and its source go into `Meta`. `agent run` and `agent acp` put it in
the request's environment after `[launch.env]`. The keeper needs nothing new,
unlike `temp_env`, whose value only the keeper knows. A value the project's
environment exports under that name is replaced.

### D3. A private link, not a runtime entry

The link is `.devcroft/<name>/agent-shell/bash`, to the runtime object's
binary. `up` creates it only when step 3 applies, and removes it otherwise. The
directory is read-only inside the sandbox, with origin `agent:<recipe>`.

`embed-brush-runtime` D6 keeps `bash` out of sessions for two reasons: a script
that asks for bash must get bash, and serving it with brush would hide every
incompatibility as brush behavior. A link in the runtime directory would put it
on `PATH` and break the first. This one answers only a process that was given
its full path. The second reason still applies to what the agent runs through
it, and D4 and D5 are the answer to that.

A child of the Bash tool can still run `$SHELL`, which Claude Code sets to the
link. That's accepted: it's the agent's own shell, and `bash` by name still
fails there.

The runtime generation stays 5: the runtime directory and the namespace don't
change. The recipe digest covers this.

### D4. Qualify first, and refuse if it fails

Before the code, the pinned Claude Code runs with the link against a list of
what its Bash tool does: the shell snapshot, `cd` carried between calls,
functions, arrays, `[[ ]]`, heredocs, `pipefail` and exit codes, a background
command, a timeout that kills the process tree, and an interrupted command.
A closure's GNU bash runs the same list as the control.

A failure that loses output, reports a wrong exit status, hangs or leaves a
process behind is blocking. Then step 3 isn't shipped: `up` fails at layer
`provider`, naming the recipe and the missing `bash`. Other differences are
published with the notice in D5.

### D5. One notice

When step 3 applies, `up` prints one line that names the agent, devcroft's
shell, what doesn't work in it and the remedy: add `bash` to the environment.
`status` shows the same. Where the session's `sh` is also the runtime's, the
existing notice carries both, so a sandbox never gets two lines for one cause.

### Alternatives considered

- **`bash` in the session's runtime directory.** The smallest change, and what
  was first proposed. It serves `bash` by name and `#!/usr/bin/env bash` with
  brush, which the `base-runtime` spec forbids.
- **`/bin/bash` in the namespace.** The same objection. It would also help
  only a re-signed agent, since the redirect reaches no other.
- **Always refuse without a project `bash`.** Never wrong, and D4's fallback.
  As the only answer, it asks for a project change to use an agent, and a mise
  project has no measured way to add a shell (`docs/known-gaps.md`).
- **A pinned GNU bash as devcroft's artifact.** The real thing. It adds a
  GPL binary to build, pin and update per platform. Worth its own change if
  brush fails D4 and refusing isn't enough.
- **`CLAUDE_CODE_SHELL` naming the runtime's `sh`.** Not measured. A `SHELL`
  ending in `/sh` was passed over, and posix mode would reject bash syntax.

## Risks / Trade-offs

- [The model writes bash that brush runs differently] → D4's list, the notice,
  and the environment's `bash` always first.
- [brush's signal defects make the Bash tool hang or leak processes on a
  timeout] → A blocking case in D4.
- [Claude Code changes how it finds a shell] → The variable is part of the
  recipe, and each new version is measured before it's qualified.
- [`CLAUDE_CODE_SHELL` is the vendor's variable, and its behavior is known only
  from measurement] → The end-to-end check in a project without `bash` becomes
  part of the recipe's evidence.

## Migration Plan

The recorded recipe governs an existing sandbox, so nothing changes until
`up --recreate`. Reverting removes the field from the recipe. The next `up`
removes the link's directory.

## Open Questions

- Do the other macOS recipes (Codex, Crush, Amp, Copilot) need a `bash`? Not
  measured. `shell_env` is general, but each recipe needs its own evidence.
