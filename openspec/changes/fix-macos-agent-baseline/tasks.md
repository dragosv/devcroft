## 1. Policy

- [x] 1.1 Replace the macOS `KEEPER_SYSTEM_READ` list's "not live-verified" comment with what the 2026-12-06 macOS run measured, and leave `/usr/share/icu` out of the list (design D1, withdrawn: it was added, then removed once `add-agent-packages` made host system data a recipe's `system_data`). Unit-test that both platforms' baseline read lists are the ones they had.
- [x] 1.2 Add `filesystem_metadata` to `CompiledPolicy` with `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, and have `compile` fill it on macOS with `/etc`, origin `baseline` (design D3). Keep it in the materialization context with the other baseline rules. Test that an artifact without the field deserializes to an empty list and renders as complete.
- [x] 1.3 In `CapabilityPlan::to_capability_set`, on macOS, emit one `(allow file-read-metadata (literal "<path>"))` platform rule per entry, escaped and not canonicalized, before `deny_writes` and `protect_local_temp`. Keep the list out of `scope_exec_to_read_grants` and `resolved_grants`. Unit-test the emitted rules and their position.
- [x] 1.4 `policy --render`: print `filesystem.metadata` after `filesystem.deny` on both platforms, `(none)` when empty. Update `tests/golden/policy_without_devenv.{macos,linux}.txt` and the render strings in `src/`.
- [x] 1.5 Sandbox tests on macOS, each with its control: opening a missing `/etc/<name>/x` (and `/private/etc/<name>/x`) fails with `ENOENT`; reading `/etc/hosts`, `stat` of it and listing `/etc` fail with `EPERM`; a missing name under `/Library` fails with `ENOENT` with no rule; `why --path /etc/hosts --op read` answers `DENIED`; reading a file under `/usr/share/icu`, which the host reads, is refused, `why` answers `DENIED`, and the render doesn't name it (D1, withdrawn). On Linux, the policy has no metadata rule and the render shows `(none)`. Report where each ran.

## 2. Sample

- [x] 2.1 `samples/devenv-claude-sample/devenv.nix`: export `CLAUDE_CODE_TMPDIR="$TMPDIR"` from `enterShell` (design D4). In its README, say why: Claude Code creates `/tmp/claude-<uid>` by a fixed path, the host's `/tmp` isn't shared on macOS, and devcroft's redirect doesn't reach Bun's call. Say too that on macOS the agent still aborts on the ICU data (D1, withdrawn). Bring the sample up on macOS and confirm the variable names the sandbox's `TMPDIR` and `claude -p` fails with `Failed to format a number`, not on `/tmp`. On Linux, if a host is available, confirm `claude -p` reaches the API. Report a Linux run that didn't happen as not run.

## 3. Measurement and documentation

- [x] 3.1 Re-run the eleven-agent matrix on macOS with this change and the committed samples, by the procedure in design D5. Record each agent's version, result, allowed and refused hosts, and any agent-side need (Aider's `osascript` attempt, for example).
- [x] 3.2 `docs/agents.md`: add a macOS section with the matrix before and after this change, the three causes and which change fixes each, and the procedure. Its "macOS: ICU data and `/tmp`" entry says a closure's Claude Code gets neither; say the sample now sets the temp variable. Drop "macOS: not run" from "Not measured", and keep what still isn't measured (real keys, logins, tool use).
- [x] 3.3 `docs/known-gaps.md`: Bun's `mkdir` of a literal `/tmp` path isn't redirected on macOS (remedy: the tool's own temp variable); a file that exists on the host under a denied directory reads as `EPERM` on macOS where Linux answers `ENOENT`, and `/home` stays unresolvable; and Antigravity stays Linux-only. Update `samples/README.md` if it describes the Claude sample's needs.

## 4. Verification

- [x] 4.1 Run `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings`, `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, `cargo test --locked --test cli_help_and_version` and `DEVCROFT_TEST_PROVIDER=test cargo test --locked --features test-support -- --nocapture` on macOS. Grep for `skipping` and report every skip. Report which of these ran on Linux, through CI or a host.
- [x] 4.2 Run `openspec validate fix-macos-agent-baseline --type change --strict`.
