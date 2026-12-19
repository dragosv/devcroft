## Why

Claude Code accepts only a shell named `bash` or `zsh` for its Bash tool. In a
macOS sandbox whose environment has neither, every Bash call fails with
`No suitable shell found`, whether or not devcroft re-signs the agent. Measured
2026-12-19 with the pinned 2.1.332 on macOS 27.3. The recipe's qualification
passed because its project had a closure's `bash`. A mise or pixi project that
installs no `bash` gets an agent that can't run a command, and `up` says
nothing.

devcroft's own shell can't stand in. Measured as Claude Code's Bash tool on the
same day, it reports success for a background job that failed, hangs on
`kill $pid; wait $pid`, and silently loses a background subshell (`design.md`).

## What Changes

- A recipe can declare `shell_env`, in `[requires.<platform>]` for macOS:
  names of variables the agent reads as the path of its `bash`. `up` decides
  the value. The recipe can't.
- `up` resolves that `bash` once: the environment's own, else the one beside
  the shell that devcroft took from the closure.
- **BREAKING**: where neither exists, `up` refuses the agent at layer `provider`
  (exit code 3). The error names the recipe, the missing `bash`, how to add it,
  and `--no-agent`. Today such a sandbox comes up with an agent whose Bash tool
  doesn't work. No published path changes yet: the embedded recipe is
  unqualified, so only a user copy of it starts.
- The `claude-code` recipe declares `shell_env = ["CLAUDE_CODE_SHELL"]` on
  `macos-arm64`.

Not in this change: giving devcroft's shell to an agent as `bash`, a pinned GNU
bash, `CLAUDE_CODE_SHELL_PREFIX` as an alternative to re-signing, Linux, and
other agents' shell detection.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `agent-packages` (from `add-agent-packages`): recipes gain `shell_env`, and
  `up` resolves and records the agent's `bash` or refuses.

`base-runtime` doesn't change: its rule that the runtime shell never serves
`bash` stays without exceptions.

## Impact

- Code: `src/agent_package/recipe.rs` and `run.rs`, `src/shell.rs`,
  `src/lifecycle/{up,state}.rs`, `src/policy/mod.rs`, `src/bin/devcroft.rs`.
- Data: `agents/seed.toml`, the generated `claude-code` recipe and its
  qualification row. The recipe's digest changes, and recipes that don't
  declare the field keep theirs.
- An existing sandbox keeps its recorded recipe until `up --recreate`.
- No new dependency, command, flag, notice, keeper protocol or runtime
  generation.
- Docs: `docs/known-gaps.md`, `docs/agents.md`, `docs/decisions.md`.
