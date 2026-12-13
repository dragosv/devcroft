## 1. Pin and inspect the artifacts

- [ ] 1.1 Download each artifact of design D1 into its own empty scratch directory and check it against its published digest (D2): GitHub asset digest or checksum file for Codex, Crush and Copilot; npm `integrity` for Amp and Qwen; `SHASUMS256.txt` for Node's current LTS; none for Cursor. Record each SHA-256 and URL.
- [ ] 1.2 List each artifact's files, its entrypoint, every Mach-O's architecture, `minos`, linked libraries (`otool -L`), and signing flags and entitlements (`codesign -d --entitlements`, measurement only). Note fat binaries and native addons the header check would refuse (design Risks), and which executables are hardened without `allow-dyld-environment-variables` (D6).

## 2. Endpoints and auth, re-measured

- [ ] 2.1 For each pinned agent outside any sandbox, with a dummy key and proxy variables pointing at a closed port, confirm the variable that moves its endpoint, the first request and the key header (D3), against a local listener that answers 401. Settle Codex's variable (or the need for `endpoint_args`) and Copilot's upstream. If Codex needs `endpoint_args`, add it to this change's spec and design before 2.2.
- [ ] 2.2 If 2.1 requires it, implement `[auth.<mode>.broker] endpoint_args` in the recipe parser, digest (fed only when declared) and keeper launch, with tests at the layer that owns each.
- [ ] 2.3 For Cursor, measure the `login` state paths the pinned version writes under `HOME` (D4).

## 3. Recipes

- [ ] 3.1 Add the six recipes to `agents/seed.toml` (with their registries), declaring `macos_signature = "adhoc"` where 1.2 found it needed, regenerate with `scripts/gen-agent-recipes.py`, and add them to `src/agent_package/embedded.rs`. Confirm the existing recipes' files and ids are unchanged.
- [ ] 3.2 For each recipe, from a user copy in a scratch project, run `agent run <recipe>` with a dummy key and record: the object path and mode, `PATH` unchanged, the first request on `broker<n>` (or Cursor's host), refused hosts, state written under `HOME`, and any `EPERM`. Fix the recipe (state paths, `launch.env`, `requires`) until it reaches its first model request, or record why it can't.

## 4. Qualification rows

- [ ] 4.1 Write one row per recipe in `agents/qualification-record.toml` per design D7, with `object_digest` for a re-signed artifact, `workspace-edit-test` and `osc7501-transport` `skipped`, and every note dated. Regenerate `docs/agents.md`'s table and check `agent list` and `up`'s refusal for one of them.

## 5. Documentation and verification

- [ ] 5.1 `docs/agents.md`: the packaged-agent status for the six recipes, the broker settings that changed since 2026-11-15, and Cursor's mode. `docs/decisions.md`: Aider and Antigravity deferred (D8) with the property that fails and what would change it.
- [ ] 5.2 Run `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings` (also `--all-targets --features test-support`), `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, `cargo test --locked --test cli_help_and_version` and `DEVCROFT_TEST_PROVIDER=test cargo test --locked --features test-support --no-fail-fast -- --nocapture` on macOS. Report every skip, and that Linux didn't run.
- [ ] 5.3 `openspec validate add-agent-recipe-matrix --type change --strict`.
