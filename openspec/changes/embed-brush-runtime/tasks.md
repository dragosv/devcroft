## 0. Upstream and evidence

- [ ] 0.1 Owner: file the brush issues drafted in `new/brush-functional-corrections-2026-11-20.md` (BR-01–BR-10). External action; not done by an agent.
  - Texts ready, reproductions re-run on the registry 0.4.0: `new/brush-issues-2026-11-24.md`.
- [ ] 0.2 Commit the spike package (`spikes/brush-uutils-native/`, `examples/brush-native-probe.rs`) from the owner's Linux host, selectively, so the qualification probes in group 4 re-run from the repo.
- [ ] 0.3 Turn the supplemental observations (`$!`, non-child `wait`, `kill` default, `EXIT` trap) into automated probes in that package.
- [x] 0.4 Measure devenv's resolved shell on Linux and macOS (not measured 2026-11-22) and confirm it comes from requisites.
  - Linux aarch64, 2026-11-24, `devenv-sample`: bash-interactive 5.3p15, first on the environment's `PATH`, **not** from requisites as assumed; `sh` and `/bin/sh` are it, `host 0`. macOS arm64 (devenv 2.4.0): the same.

## 1. The runtime shell

- [x] 1.1 Promote `brush-core` and `brush-builtins` to `[dependencies]` at a pinned revision; record source revision and lockfile hash in the generation identity.
  - Registry `=0.5.0`, `=0.2.0`, and `brush-interactive =0.4.0` (`minimal`) for the read loop. The lockfile's revision is the pin; no Git source.
- [x] 1.2 Adaptor: `Shell::builder` with profile and rc skipped, no `ENV`/`BASH_ENV`/config-file evaluation, explicit cwd, name and positional arguments, `run_dash_c_command`, current-thread Tokio, explicit mapping of exit, signal termination and interpreter errors.
  - Multi-thread Tokio, not current-thread: that one deadlocks on a substitution larger than a pipe (measured). Input backend of devcroft's own, a complete command at a time.
- [x] 1.3 `sh` dispatch through the multicall, in a dedicated child; POSIX mode on when invoked as `sh`.
- [x] 1.4 Tests: hostile `.bashrc`, `.profile`, `BASH_ENV`, `ENV` and brush config file write no marker; `set -o` shows posix on as `sh`; quoting, positional arguments, exit codes and `SIGPIPE` controls from the spike stay green.
  - `tests/runtime_shell.rs`; `SIGPIPE` not covered there.

## 2. Slice A — runtime shell where the environment has none

- [x] 2.1 `src/shell.rs`: third resolution step (runtime shell) after requisites; `Meta.shell` keeps the launch form (`sh` link) for it.
- [x] 2.2 Remove the host shell file grant (Linux) and `/bin` + `/var/select` (macOS) from the mise and pixi paths; the common layer never grants a host shell.
  - The layer, its origin and its grants are gone; `Meta.host_shell_grants` is only read, for 2.6.
- [x] 2.2a Before 2.2 removes the host shell grant on macOS: measure `go test` and `go generate` in a mise sandbox without it. mise's official Go is hardened and drops the exec redirect, so its children may meet `EPERM` at `/bin/sh` (`add-macos-exec-redirect` 0.6). If ordinary workloads break, report to the owner first.
  - Measured 2026-11-24 (design.md): `go run` and `go test` programs lose absolute paths and shebangs, with a `-exec` remedy that works; `go generate` of a `#!/bin/sh` script breaks with none. **Owner, 2026-11-24: remove the host shell and add the `-exec`.** Implemented (`redirect::go_flags`), where the project's GOFLAGS has no `-exec`. GNU make from conda-forge checks `access()` first, which hid behind the `/bin` grant: the redirect answers `access` and `stat` too.
- [x] 2.3 The namespace entry for `sh` follows the resolved shell, so `/bin/sh` and `sh` agree on every row.
- [x] 2.4 Provenance witness: mise and pixi `sh` and `/bin/sh` become `runtime:gen-N`; nix, devbox, flox keep `closure:`; no `host:` entry remains for any non-native provider.
  - mise asserted on both platforms (`host 0`); pixi measured through its own e2e, which has no such assertion.
- [x] 2.5 Tests: a pixi sample without bash runs its activation and a `#!/bin/sh` script; adding `bash` from conda-forge makes `/bin/sh` that bash; `#!/bin/bash` fails without bash and no host bash runs; `tests/mise_provider_e2e.rs` still passes; a nix sandbox's `/bin/sh` is still the closure's bash.
  - `tests/pixi_provider_e2e.rs` (without bash on its sample, with bash on `tests/fixtures/pixi-bash`), `tests/mise_provider_e2e.rs`; nix in `tests/macos_exec_redirect.rs` and `tests/runtime_namespace.rs`. Found by it: on macOS the keeper's own exec of a `#!/bin/sh` script or a base name's path was not redirected; it is now (`redirect::rewrite`).
- [x] 2.6 `up` prints the removed host grants once for affected projects; README and `docs/known-gaps.md` note the BREAKING change and the remedy.

## 3. Slice B — interactive fallback (after the HUP/TERM part of BR-01 is fixed upstream)

- [ ] 3.1 `devcroft shell` and SSH login use the runtime shell when `$SHELL` selects none, under the existing `exec` contract.
- [ ] 3.2 Basic line input when the terminal does not answer cursor-position queries.
- [ ] 3.3 History under the sandbox `HOME`, saved on disconnect (within the keeper's grace) and on `down`; tests for both, plus persistence across `down`/`up`.

## 4. Qualification records — per pinned revision

- [x] 4.1 Trap handlers on a real `TERM`: in a builtin-only loop, during `read`, during `wait`.
- [x] 4.2 `trap ''` ignores `TERM`, `HUP`, `INT`, each in a fresh process.
- [x] 4.3 `$!` non-empty and valid; `wait "$!"` returns 0 and 7 for children exiting 0 and 7; non-child `wait` returns 127.
- [x] 4.4 Bare `kill PID` sends `TERM` to an independent target.
- [x] 4.5 POSIX mode as `sh`; differences from dash on a small POSIX corpus recorded.
- [x] 4.6 Startup budget declared (proposed: `brush_core` `-c :` median ≤ 2× bash on the same host) and measured on Linux and macOS.
  - Release builds, 2026-11-24, medians. Linux aarch64 (200): runtime 0.86 ms, closure bash 5.3 0.76, host bash 0.31, dash 0.17. macOS arm64 (100): runtime 5.52, closure bash 5.97, host bash 2.18, dash 1.79, `true` 1.54. Within 2x of the bash a closure supplies (1.1x, 0.9x), not of the host's (2.8x, 2.5x). The closure's is the one a sandbox would otherwise run.
- [x] 4.7 Record each result against the revision and executable hash in `docs/base-runtime.md`; every unqualified behaviour listed in `docs/known-gaps.md` for runtime-shell sandboxes, and surfaced by `status` there.

## 5. Documentation and verification

- [x] 5.1 `docs/base-runtime.md`: the shell, its place in resolution, its startup policy, the slices and the qualification records.
- [x] 5.2 Regenerate `THIRD-PARTY-LICENSES.md`; measure the integrated binary size.
  - 572 dependencies. Linux aarch64 release stripped 38,077,784 bytes, +4.7 MB on 33,356,376. Two `uucore` (0.8.0 through brush).
- [ ] 5.3 `cargo build`, `fmt`, `clippy`, `doc --no-deps`, `test`, skip inventory recorded.
- [ ] 5.4 `openspec validate embed-brush-runtime --type change`.

## 6. Close what the 2026-11-25 review found

These reopen the parts of checked tasks whose evidence is incomplete. Each closes only with the test or the record it names.

- [ ] 6.1 `SIGPIPE` (task 1.4): add the case to `tests/runtime_shell.rs`.
- [ ] 6.2 `runtime_shell_notice()` (task 4.7, `src/runtime/layer.rs`): name every measured defect, including an `EXIT` trap in a subshell, `kill PID` and `kill -0 PID`, and `export` from an expansion.
- [ ] 6.3 Startup budget (task 4.6): record the slice A comparison against the host shell it replaced (about 2.8× on Linux, 2026-11-24) as an owner decision, separately from the slice B comparison against a closure bash.
- [ ] 6.4 The macOS redirect’s `stat` interposition (`src/runtime/redirect.c`): either narrow it to `access`/`faccessat`, or specify the metadata behavior with symlink semantics, honored flags and `lstat`/`AT_SYMLINK_NOFOLLOW` tests. Update the gap in `docs/known-gaps.md` when it closes.
- [ ] 6.5 Generation identity (task 1.1): record the lockfile hash and the source revision or executable hash D4 asks for, or record the decision to accept registry version plus Cargo checksum instead.
- [x] 6.6 Upgrade to `brush-core` 0.6.0, `brush-builtins` 0.3.0 and `brush-interactive` 0.5.0 as runtime generation 3 (2026-12-03). Measured on macOS arm64: the `IFS`, `printf` and `export`-from-expansion defects are fixed; signal traps, an `EXIT` trap in a subshell and `$!` (also `jobs -p`) are not. `InputBackend::read_line` became async.
- [ ] 6.7 Remeasure generation 3 on Linux aarch64 with `spikes/brush-runtime/qualify.py`, and update `docs/known-gaps.md` and `docs/base-runtime.md`.

