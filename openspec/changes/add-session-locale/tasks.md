## 1. Resolution, precedence and the SSH amendment

- [x] 1.1 Add `SessionLocale { value: Option<String>, source, reason: Option<String> }` and resolve it at `up` from the provider's environment and `[env] vars`/`forward`, with the precedence of design D2. Pass `LANG` through `KeeperEnv` only for the default; provider and manifest values already travel in `env`.
- [x] 1.2 Check manifest-supplied locale values (D2, D3) and fail at layer `config`, exit 2, naming the variable, value, source and reason; accept `C`/`POSIX` unchecked.
- [x] 1.3 Print the single fallback warning of D5 when the default doesn't load or the C library can't be identified.
- [x] 1.4 Drop `LANG` and `LC_*` from `env_allowed` in `src/ssh/server.rs`, keeping `TERM`, and amend `add-mvp-core`'s `ssh` requirement "SSH feature coverage for editors" so its allowlist reads `TERM` only, citing this change (D6).
- [x] 1.5 Apply the same resolution to fleet agents (`src/fleet/project.rs`, where fleet composes an agent's environment). Fleet is Linux-only, so it is compiled and unit-covered through `crate::locale`, not run.

## 2. macOS check and grant

- [x] 2.1 macOS loader check (D3): `<name>` loads when `/usr/share/locale/<name>/LC_CTYPE` exists; unit tests for `C.UTF-8`, `ro_RO.UTF-8`, an unknown name, a path-like name (`../x`, `/x`) refused without touching the filesystem outside `/usr/share/locale`.
- [x] 2.2 Add `Origin::EnvLocale` (`env:locale`) with parse and display, grant `/usr/share/locale` read-only on macOS in every compiled policy, remove `Origin::BrewSystemData` and its grant from `with_brew_prefix`, and update the `why` tests.
- [x] 2.3 Add `env:locale` to the origin table in `docs/invariants.md` and remove `brew:system-data`; update `add-brew-package-layer` design D5 and task 6.6 to point here.

## 3. Inspectability

- [x] 3.1 Record `session_locale` in `Meta` (`#[serde(default)]`), and show it in `status` and `doctor` (D7); an absent field shows as not recorded.
- [x] 3.2 Rewrite the locale section of `docs/known-gaps.md`: default, override, the SSH change with its `[env] forward = ["LANG"]` remedy, and the host-data caveat.

## 4. Linux (needs a Linux host)

- [ ] 4.1 Implement the Linux check of D3: collect `PT_INTERP` of ELF files on the provider's `PATH` entries, identify glibc by the version string in the `libc.so.6` beside each interpreter (read, never executed), musl by its loader name; unit tests with fixture ELF headers.
- [ ] 4.2 Parse the locale-archive name table (glibc `locarchive.h`) and `LOCPATH/<name>`; unit tests with a fixture archive.
- [ ] 4.3 Measure on a Linux host: a nix closure with glibc ≥ 2.35 (default applies), one with `LOCALE_ARCHIVE` and an `en_US.UTF-8` override, a pixi environment on the host's glibc (and whether the host archive under `/usr/lib/locale` is visible in the view), and a closure whose glibc is older than 2.35 (one warning). Revise D3 with what they show.

## 5. Verification

- [x] 5.1 macOS e2e, guarded on `policy::backend_supported()`: default `LANG=C.UTF-8` in `exec`, `ssh` and a hook; `perl -e 1` prints no locale warning; an override that loads; an override that doesn't fails `up` with exit 2; the host's `LANG` doesn't arrive; an SSH client's `LANG` is ignored. Done as `tests/session_locale.rs` (test row: default, host `LANG` excluded, `status`, refused and accepted overrides, boundary) plus a unit test of the SSH allowlist; measured by hand on the pixi row: SSH with `SendEnv LANG LC_*` gets `C.UTF-8`, a hook sees `C.UTF-8`, a forwarded unloadable value fails `up`. Neither row has `perl`; `python3`'s `setlocale(LC_ALL, "")` stood in for it.
- [x] 5.2 Boundary: a read of `/usr/share/locale/C.UTF-8/LC_CTYPE` is permitted and a write under `/usr/share/locale` and a listing of `/usr/share/i18n` are denied, on macOS; on Linux, no grant is added.
- [x] 5.3 Run the CI commands from AGENTS.md, grep the test output for `skipping`, and report OS, backend, provider rows and skips. Ran 2026-12-13 on macOS 15.8.3 (Seatbelt), row `test`: 917 passed across 114 binaries. Two failures predate this change and fail identically without it: `broker_claude` (Bun in claude-code: `Failed to format a number`) and `pixi_provider_e2e::locked_restore…` (`object … survived its last reference`). `tooling_layer` failed on an HTTP 504 from a Nix cache and passed on rerun. The `ssh_channels` allowlist test and the macOS policy golden were updated for D6 and D4. Skips are Linux-only namespaces, flox without a FloxHub login, and the `test-row-sh` example, which the new cargo build layout puts beyond `bundled_row_shell()` (`DEVCROFT_TEST_ROW_SHELL` set; 7 tests still look for it themselves).
- [x] 5.4 `openspec validate add-session-locale --type change --strict` and `openspec validate add-mvp-core --type change --strict`.
