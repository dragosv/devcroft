## 1. Safe `ssh-config --diff` and atomic `--write`

- [x] 1.1 Refactor `src/ssh/config.rs` with `SshConfigError` (`Unreadable`, `Ambiguous`, `Io`), pure `plan_managed_section`, unified diff rendering, and atomic temp-file + rename writes in `write_managed_section`.
- [x] 1.2 Export the planner in `src/ssh/mod.rs` and wire `devcroft ssh-config --diff` in `src/bin/devcroft.rs` (zero key generation, zero writes) + update `USAGE`.

## 2. `status --next` recommendations

- [x] 2.1 Add `NextStep` and `recommend_next_steps(&StatusView)` in `src/lifecycle/status.rs` (plus optional `next_steps` field on `StatusView` when requested) enforcing real commands, target validity, and `--plan` before `--recreate`.
- [x] 2.2 Wire `--next` into `cli_status` (both text and `--json --next`) and update `USAGE`.

## 3. `why --env --recorded` and `why --exec`

- [x] 3.1 Implement `why --env <NAME> --recorded` in `cli_why` inspecting recorded `Meta` and `PolicyArtifact` origins only (never printing values).
- [x] 3.2 Implement `why --exec <CMD>` in `cli_why` inspecting recorded `Meta.base_runtime` provenance + compiled policy for absolute paths with explicit caveat.
- [x] 3.3 Update `USAGE` for `why`.

## 4. `policy --diff`

- [x] 4.1 Implement `policy::diff_labeled` in `src/policy/render.rs` (and export from `src/policy/mod.rs`) separating manifest runtime differences, `up`-only recorded grants, and provisioning allowlist differences.
- [x] 4.2 Wire `--diff` into `cli_policy` (requiring verified recorded artifact, compiling desired with `trust::admit_read_only`) and update `USAGE`.

## 5. Tests and verification

- [x] 5.1 Update `tests/cli_help_and_version.rs` for the new documented flags.
- [x] 5.2 Add `tests/ux_diagnostics_phase2.rs` covering `ssh-config --diff` (zero writes, keypair untouched, byte-for-byte parity with `--write`, unreadable & ambiguous config refusals), `status --next` (text + JSON, stale/drifted preflight-before-recreate, failed service, missing manifest), `why --env --recorded` (no values leaked), `why --exec` (known vs unknown utility + caveat), and `policy --diff` (runtime diff, up-only separation, provisioning separation, unrecorded refusal).
- [x] 5.3 Run `openspec validate add-ux-diagnostics-phase2 --type change --strict`, `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings`, `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, and all unit + integration tests.
