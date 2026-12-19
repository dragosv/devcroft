## 1. Qualify the runtime shell as the agent's shell

- [ ] 1.1 With the pinned Claude Code 2.1.332 and `fake-llm` on `macos-arm64`, run design D4's list through `agent run` from a user copy of the recipe, with `CLAUDE_CODE_SHELL` naming a `bash` link to the runtime shell. Run the same list on a closure's GNU bash as the control. Assert each command's output and exit status from the recorded `tool_result`, not only that the turn went on.
- [ ] 1.2 Record the results in this change's `design.md`. If a blocking case fails, replace step 3 of D2 with the refusal D4 describes, update both specs, and confirm with the owner before group 2.

## 2. Recipe field

- [ ] 2.1 Add `shell_env` to the macOS platform tables in `src/agent_package/recipe.rs`, with the name and collision checks. Feed it to the recipe digest only when it's declared.
- [ ] 2.2 Test parsing, each refusal, the merge and the digest. Confirm that every other embedded recipe keeps its digest.

## 3. Resolution and the link

- [ ] 3.1 In `src/shell.rs`, resolve `bash` by D2's steps 1 and 2, sharing the grant rule with `sh`. Test an environment `bash`, a closure `bash`, a host-only `bash` and a multicall binary.
- [ ] 3.2 In `up`, create `agent-shell/bash` only when step 3 applies, and remove the directory otherwise. Grant it read-only with origin `agent:<recipe>`, and protect it from writes inside the sandbox.
- [ ] 3.3 Record the path and its source in `Meta`. Read older records without the field.
- [ ] 3.4 Set the variables from the record in `agent run`, after `[launch.env]`, and in `agent acp` when it lands. Show them in `policy --render`. Keep `why`, `doctor` and `status` consistent.
- [ ] 3.5 Print the notice from D5 in `up` and `status`, merged with `runtime_shell_notice` when both apply. Test the count from a child process.
- [ ] 3.6 Correct the comments in `src/runtime/sh.rs` that say the name `bash` never reaches a session.

## 4. Boundary tests on macOS

- [ ] 4.1 In a sandbox that uses the link, confirm that `bash` by name, `/bin/bash` and `#!/usr/bin/env bash` fail from a session and from the agent, and that the agent's shell runs.
- [ ] 4.2 Confirm that the link and its directory can't be replaced, removed or renamed from inside, with a permitted project write as the control.
- [ ] 4.3 Confirm that adding `bash` to the environment and recreating removes the link and selects the environment's `bash`.

## 5. The Claude Code recipe

- [ ] 5.1 Declare `shell_env = ["CLAUDE_CODE_SHELL"]` for `macos-arm64` in `agents/seed.toml`, and regenerate with `scripts/gen-agent-recipes.py`.
- [ ] 5.2 Measure the recipe again through `agent run`, in a project without `bash` and in one whose closure has it. Update the qualification row's evidence with the OS and the project used. Keep the row `unqualified` while `osc7501-transport` is skipped.

## 6. Specs and documentation

- [ ] 6.1 Amend `embed-brush-runtime`'s requirement "Explicit interpreters are never redirected to the runtime shell", and its D6, with the one exception in this change's `base-runtime` delta.
- [ ] 6.2 Update `docs/base-runtime.md` ("It never serves `bash`"), `docs/agents.md` and the two `docs/known-gaps.md` entries. State that Linux isn't measured.
- [ ] 6.3 Run `openspec validate --type change --strict` on this change and on `embed-brush-runtime`, and the commands in `AGENTS.md`. Report the host, the provider rows and every skip.
