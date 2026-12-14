## 1. Measure (gate, design D1)

- [x] 1.1 With Claude Code 2.1.332 (`downloads.claude.ai`, SHA-256 `5b8214f8…700f`) and `DYLD_INSERT_LIBRARIES` naming a probe library, record on macOS whether (a) the library loads in the hardened process, (b) `DYLD_*` stays in its own environment (`BUN_BE_BUN=1` with `-e`), (c) a child it spawns sees it. Repeat after an ad-hoc re-sign without the hardened runtime (host `codesign` is allowed here, as measurement only). Record macOS version and results in `docs/known-gaps.md`. If (a) already holds, stop and record why.
- [x] 1.2 Run the re-signed binary with `--version` and one prompt against a dummy key, and note whether it checks its own signature or team id, and whether its entitlements (`automation.apple-events`, `device.audio-input`) matter for a run.

## 2. Signer

- [x] 2.1 Move the spike's Mach-O parsing (`spikes/zerobrew-signer/src/macho.rs`) into the crate as a module, thin and fat, with bounds checks returning `Result`. No new crate unless the parser can't cover the measured layout (design D4). (The brew applet had already ported it as `src/brew/macho.rs`; it moved to `src/macho/`, shared, with fat slice bounds checked.)
- [x] 2.2 Write an ad-hoc signature as design D4 says: one SHA-256 CodeDirectory, `CS_ADHOC` only, the old identifier and page size, the exec segment from `__TEXT`, empty requirements, no entitlements, CMS or alternate directories, inside the existing `LC_CODE_SIGNATURE` region (its `datasize` kept); refuse a file whose signature wouldn't fit. Unit-test on small fixtures: ad-hoc, linker-signed and certificate-signed inputs, thin and fat, truncated and malformed headers, and byte-identical output across two runs.
- [x] 2.3 In a macOS test, re-sign a copy of a hardened binary, check it with the host's `codesign -v` (test only), run it, and confirm `DYLD_INSERT_LIBRARIES` loads a probe library into it.

## 3. Recipe and materialization

- [x] 3.1 Add `macos_signature = "adhoc"` to recipe artifacts (design D2): refused on a non-macOS platform or with another value at layer `config`; fed to `object_id` and `recipe_digest` only when set, with golden vectors showing unchanged ids without it.
- [x] 3.2 In `AgentStore::materialize`, after `download_verified` and extraction and before `verify_object_headers`, re-sign every Mach-O of a declared artifact; fail at layer `provider`, publishing nothing, if none is found or one is refused. Test a digest mismatch refuses before re-signing, and two materializations give the same content digest.
- [x] 3.3 `agent list` marks the recipe re-signed on that platform; `up` prints the one disclosure line (design D6). Test both.
- [x] 3.4 Amend `add-agent-packages`' qualification-record requirement with a task there for `object_digest`; add the field to `src/agent_qualification.rs`, refuse a re-signing recipe's row without it, and test.

## 4. Claude Code

- [x] 4.1 Declare `macos_signature = "adhoc"` on the `claude-code` 2.1.332 `macos-arm64` artifact in `agents/seed.toml`, regenerate, and through `agent run` from a user copy confirm the library is loaded and a literal `/bin/sh -c true` from the agent's process runs (a `fake-llm` tool call when `add-claude-agent-recipe` 2.3 lands; until then, the measurement of 1.1 on the materialized object). Report what ran and what was inferred.

## 5. Documentation and verification

- [x] 5.1 `docs/threat-model.md`: what the agent process loses and that the policy is unchanged. `docs/known-gaps.md`: the measurement, the vendor Keychain consequence, and that an agent which checks its own signature can't declare the field. `docs/agents.md`: note the re-signed recipe. `add-claude-agent-recipe` 1.1: point its hardened-runtime note here.
- [x] 5.2 Run `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings` (also `--all-targets --features test-support`), `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, `cargo test --locked --test cli_help_and_version` and `DEVCROFT_TEST_PROVIDER=test cargo test --locked --features test-support --no-fail-fast -- --nocapture` on macOS. Report every skip and that Linux didn't run.
- [x] 5.3 `openspec validate add-agent-adhoc-resign --type change --strict`.

## 6. Review follow-ups

- [x] 6.1 Keep an image already signed ad-hoc without `CS_RUNTIME` and without a CMS blob (a linker-signed dylib) instead of refusing it; count kept images toward "the artifact yields a signable image". Test a mixed archive.
- [x] 6.2 Refuse a signature that doesn't end its slice and an executable without `__TEXT`; test both, and a dylib without `__TEXT` signs.
- [x] 6.3 Bind `object_digest` in `up`: for an embedded re-signing recipe, compare the materialized object's receipt with the qualified rows' `object_digest` and refuse at layer `config` before teardown (design D5). Test a matching and a different digest.
- [x] 6.4 Print the disclosure after `up`'s checks, also when already up, and from `agent install` and `agent run` re-materialization (design D6).
- [x] 6.5 Spec, proposal and design: signable images instead of "every Mach-O", no thin-and-fat promise for agents, `object_digest` per platform object, the Keychain consequence as inferred, the threat nuance (library validation already off for Claude Code, one host user on macOS, Mode 2 a design), `--file-only` unaffected. Docs updated to match.
- [x] 6.6 Run the store test on every host with a synthetic macOS platform instead of gating it on macOS.

## 7. Second review

- [x] 7.1 Run the D5 check in `agent run` too, on an object found in the store and on one rebuilt (`check_qualified_object`, shared with `up`). Test that a found object no row measured is refused at layer `config`, and that a user copy isn't gated.
- [x] 7.2 Seal the published object with canonical modes so the receipt doesn't depend on the `umask`. Test receipts from two child processes under `022` and `077`.
- [x] 7.3 Refuse a hard link from one artifact into another's file when their `macos_signature` differ, before re-signing. Test the refusal and a same-policy control whose vendor bytes are unchanged.
- [x] 7.4 Create the signer's temporary exclusively under a random name. Test that a member named like the old fixed temporary keeps its name and content, and nothing is left behind.
- [x] 7.5 Print `up`'s disclosure from the recorded recipe after the keeper started and on the already-up path (it was missing there and printed before the keeper could still fail). `tests/agent_up_policy.rs` runs three `up`s in a child of the test binary (libtest captures an in-process `println!`) and counts the lines on its stdout: one on start, one when already up, none on a failed `up` (macOS; the already-up count fails on the old code).
- [x] 7.6 Check `__TEXT` before keeping an image that is already ad-hoc. Test an ad-hoc executable without `__TEXT` is refused and an ad-hoc dylib without it is kept.
