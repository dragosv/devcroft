## 1. Qualify the runtime shell as the agent's shell

- [x] 1.1 With the pinned Claude Code 2.1.332 and `fake-llm` on `macos-arm64`, run the list in design D3 through `agent run` from a user copy of the recipe, with `CLAUDE_CODE_SHELL` naming a `bash` link to the runtime shell. Run the same list on a closure's GNU bash as the control. Assert each command's output and exit status from the recorded `tool_result`, not only that the turn went on.
- [x] 1.2 Record the results in `design.md`. Blocking cases failed, so on 2026-12-19 the owner chose the refusal over the private link. The proposal, the design and the specs were rewritten for it.

## 2. Recipe field

- [x] 2.1 Add `shell_env` to the macOS platform tables in `src/agent_package/recipe.rs`, with the name and collision checks. Feed it to the recipe digest only when it's declared.
- [x] 2.2 Test parsing, each refusal, the merge and the digest. Confirm that every other embedded recipe keeps its digest.

## 3. Resolution and refusal

- [x] 3.1 In `src/shell.rs`, resolve `bash` by D2's two steps, sharing the grant rule with `sh`. Test an environment `bash`, a closure `bash`, a host-only `bash`, a multicall binary and no `bash`.
- [x] 3.2 In `up`, resolve it beside the `requires.runtime_env` check, before the state directory is created. Where there's none, fail at layer `provider` with D4's message. Test the exit code and the message. On a first `up`, test that no record is left and no keeper runs. Include `--no-agent` as the permitted control.
- [x] 3.3 Test `up --recreate` on a running sandbox whose environment lost its `bash`: it fails, says that the sandbox is down, and keeps the previous record.
- [x] 3.4 Record the path in `Meta`. Read older records without the field.
- [x] 3.5 Set the variables from the record in `agent run`, after `[launch.env]`, and in `agent acp` when it lands. Show them in `policy --render`. Keep `why`, `doctor` and `status` consistent.

## 4. The Claude Code recipe

- [x] 4.1 Declare `shell_env = ["CLAUDE_CODE_SHELL"]` for `macos-arm64` in `agents/seed.toml`, and regenerate with `scripts/gen-agent-recipes.py`.
- [ ] 4.2 Measure the recipe again through `agent run`: a pixi project with `bash` on `PATH`, a flox project whose closure alone has it, and a project without it, which `up` refuses. Update the qualification row's evidence with the OS and the projects used. Keep the row `unqualified` while `osc7501-transport` is skipped. (pixi with and without `bash` done 2026-12-19; the flox project needs a working Nix daemon.)

## 5. Documentation

- [x] 5.1 Update `docs/agents.md` and the Claude Code entries in `docs/known-gaps.md`: the recipe needs a `bash`, `up` refuses without one, a mise project has no measured way to add one, and Linux isn't measured.
- [x] 5.2 Add to the runtime shell's table in `docs/known-gaps.md` what 1.1 found and the table lacks: a background subshell that is lost, `${#s}`, `globstar`, `declare -n`, `wait -n` and `printf '%(…)T'`.
- [x] 5.3 Record in `docs/decisions.md` why devcroft's shell isn't given to an agent as `bash`, and which measured property would reopen it.
- [ ] 5.4 Run `openspec validate add-agent-bash-shell --type change --strict` and the commands in `AGENTS.md`. Report the host, the provider rows and every skip.
