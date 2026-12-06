## 0. Preconditions and measurement

- [ ] 0.1 Measure the baseline on macOS arm64 and Linux aarch64: the stripped `devcroft` size and the shipped-dependency count from `scripts/gen-third-party-licenses.py`. Record both in `design.md`. With the 18 crates added on a branch, record the new dependencies and their licences, and replace the proposal's licence sentence with the result.
- [ ] 0.2 Grep `samples/`, `tests/` and the docs for any manifest granting one of the 18 names under a host `bin` directory. Record the result.
- [ ] 0.3 Check whether the agent half of the option corpus (`add-own-userland` 5.1) exists yet. If it does, replace D4's option list with the corpus wherever the corpus covers a name.
- [ ] 0.4 Amend `add-own-userland`'s `base-runtime` requirement "The utility inventory is qualified and published" (spec text only): a name admitted by a recorded judgment, with no corpus evidence, is qualified against the option list its admitting change records, until the corpus covers it. Add a scenario for it. Run `openspec validate add-own-userland --type change --strict`.

## 1. Inventory

- [ ] 1.1 Add the 18 `uu_*` crates at `=0.13.0` to `[dependencies]` for qualification. Confirm no second `uucore` version appears in `Cargo.lock`. After the decision (3.1), keep only the admitted names' crates.
- [ ] 1.2 Add one `applets!` row per name in `src/runtime/applets.rs`, in `BASE_NAMES` order. Update `the_inventory_is_the_coreutils_floor_of_the_base_names` so the count is the floor plus the admitted names, taken from the admitted list rather than a literal (57 only if all 18 are admitted).
- [ ] 1.3 In `src/runtime/mod.rs`: add the names to `BASE_NAMES`, and set `GENERATION` and `BASE_NAMES_REVISION` to the next numbers (D5: 4 and 2 if this change lands first, otherwise 5 and 3).
- [ ] 1.4 Regenerate `THIRD-PARTY-LICENSES.md`. Check `cargo package --locked --allow-dirty --no-verify --list` and confirm the install still puts one binary on `PATH`.

## 2. Qualification

- [ ] 2.1 `tests/runtime_applets.rs`: one dispatch test per admitted applet, generated from the admitted list, and a `--help` test that checks for real text, not translation keys.
- [ ] 2.2 Run each D4 option row against GNU coreutils from a nix closure on macOS arm64 and Linux aarch64. Record pass/differs per row in `design.md`.
- [ ] 2.3 `timeout` inside a real sandbox on both OSes: the child is killed after N seconds, the exit status is 124, `-s KILL` works, and no orphan process is left. Then cancel the session while `timeout` runs, in two topologies: `timeout` as the session's command, and `timeout` under a shell that stays running and waits for it (the spec's two scenarios). Cancel through an interrupted `exec`, and through an ACP cancel if `add-agent-editor-acp` has landed. After the keeper's cleanup, list the session's processes and confirm that the wrapper, its child and the child's descendants are all gone. Record what GNU `timeout` does in the same cases. This result is `timeout`'s admission condition (design D4): if any process survives, record it and reject `timeout` in 3.1.
- [ ] 2.4 Provider-row witness: in a pixi or mise sandbox, each admitted name records `runtime:gen-N` in both lookup forms. In a nix sandbox, each records `closure:`. For whichever of `whoami` and `nproc` is admitted, run it inside a sandbox on both OSes, and in a Linux fleet agent with `--host-root` and with `--fleet-cpus`. Record each result beside GNU's from the same sandbox.
- [ ] 2.5 `config` test, only if `base64` is admitted and `remove-manifest-filesystem` hasn't landed: a non-native manifest granting `/usr/bin/base64` is refused at layer `config` with exit 2. A swift manifest is not refused (research build only, since `exclude-swift-from-standard-build`). Otherwise, skip this test and say why: `remove-manifest-filesystem` tests its own refusal.

## 3. Decision and docs

- [ ] 3.1 Owner decision per name, recorded in `docs/decisions.md` (judgment or corpus evidence, the qualification result, the size delta, and for `timeout` the 2.3 cancellation result). Remove rejected names from the inventory, `BASE_NAMES`, `Cargo.toml` and the tests, and re-run 1.2's count and 2.1's generated tests.
- [ ] 3.2 `docs/base-runtime.md`: a generation row, the new base names revision, and the published differences with the `coreutils` remedy. Fix the section title that still says "The runtime (generation 2)".
- [ ] 3.3 `docs/known-gaps.md`: note that the `kill` applet does not change brush's `kill` builtin (D3).
- [ ] 3.4 Run the CI commands from `AGENTS.md`. Report the OS, backend, provider rows and every `skipping` line.
- [ ] 3.5 `openspec validate add-runtime-coreutils-extension --type change --strict`.
