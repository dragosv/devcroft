## Why

Claude Code accepts only a shell named `bash` or `zsh` for its Bash tool. In a
macOS sandbox whose environment has neither, every Bash call fails with
`No suitable shell found`, whether or not devcroft re-signs the agent. Measured
2026-12-19 with the pinned 2.1.332 on macOS 27.3. The recipe's qualification
passed because its project had a closure's `bash`, so a mise or pixi project
that installs no `bash` would get an agent that can't run a command.

## What Changes

- A recipe can declare `shell_env`, in `[requires.<platform>]` for macOS:
  names of variables the agent reads as the path of a bash-compatible shell.
  `up` decides the value. The recipe can't.
- `up` resolves that shell once: the environment's own `bash`, else the `bash`
  beside the shell that devcroft took from the closure, else a link named
  `bash` to devcroft's runtime shell.
- The link is private to the agent. It lives in its own directory, outside
  `PATH`, the runtime directory and the namespace. `bash` by name,
  `/bin/bash` and `#!/usr/bin/env bash` keep failing where the environment
  has no bash.
- `up` and `status` say when an agent runs on devcroft's shell under that
  name, what doesn't work in it, and that adding `bash` to the environment
  replaces it.
- The `claude-code` recipe declares `shell_env = ["CLAUDE_CODE_SHELL"]` on
  `macos-arm64`.
- The runtime shell is qualified as Claude Code's Bash tool before any of this
  ships. If it fails, `up` refuses the agent in such a project and names the
  missing `bash` instead.

Not in this change: `CLAUDE_CODE_SHELL_PREFIX` as an alternative to
re-signing, a pinned real bash, Linux, and other agents' shell detection.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `agent-packages` (from `add-agent-packages`): recipes gain `shell_env`, and
  `up` resolves and records the agent's shell.
- `base-runtime` (from `embed-brush-runtime`): the runtime shell may be reached
  under the name `bash` by an agent's own variable. The requirement "Explicit
  interpreters are never redirected to the runtime shell" gets that one
  exception, through a task here, since that change is still active.

## Impact

- Code: `src/agent_package/recipe.rs` and `run.rs`, `src/shell.rs`,
  `src/runtime/layer.rs`, `src/lifecycle/{up,state,status}.rs`,
  `src/policy/mod.rs`, `src/bin/devcroft.rs`.
- Data: `agents/seed.toml`, the generated `claude-code` recipe and its
  qualification row. The recipe's digest changes, and recipes that don't
  declare the field keep theirs.
- An existing sandbox keeps its recorded recipe until `up --recreate`.
- No new dependency, command, flag, keeper protocol or runtime generation.
- Docs: `docs/known-gaps.md`, `docs/base-runtime.md`, `docs/agents.md`.
