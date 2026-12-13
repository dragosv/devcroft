## 1. Resolution, precedence and the SSH amendment

- [ ] 1.1 Add `SessionLocale { value: Option<String>, source, reason: Option<String> }` and resolve it at `up` from the provider's environment and `[env] vars`/`forward`, with the precedence of design D2. Pass `LANG` through `KeeperEnv` only for the default; provider and manifest values already travel in `env`.
- [ ] 1.2 Check manifest-supplied locale values (D2, D3) and fail at layer `config`, exit 2, naming the variable, value, source and reason; accept `C`/`POSIX` unchecked.
- [ ] 1.3 Print the single fallback warning of D5 when the default doesn't load or the C library can't be identified.
- [ ] 1.4 Drop `LANG` and `LC_*` from `env_allowed` in `src/ssh/server.rs`, keeping `TERM`, and amend `add-mvp-core`'s `ssh` requirement "SSH feature coverage for editors" so its allowlist reads `TERM` only, citing this change (D6).
- [ ] 1.5 Apply the same resolution to fleet agents in `src/fleet/supervisor.rs`.

## 2. macOS check and grant

- [ ] 2.1 macOS loader check (D3): `<name>` loads when `/usr/share/locale/<name>/LC_CTYPE` exists; unit tests for `C.UTF-8`, `ro_RO.UTF-8`, an unknown name, a path-like name (`../x`, `/x`) refused without touching the filesystem outside `/usr/share/locale`.
- [ ] 2.2 Add `Origin::EnvLocale` (`env:locale`) with parse and display, grant `/usr/share/locale` read-only on macOS in every compiled policy, remove `Origin::BrewSystemData` and its grant from `with_brew_prefix`, and update the `why` tests.
- [ ] 2.3 Add `env:locale` to the origin table in `docs/invariants.md` and remove `brew:system-data`; update `add-brew-package-layer` design D5 and task 6.6 to point here.

## 3. Inspectability

- [ ] 3.1 Record `session_locale` in `Meta` (`#[serde(default)]`), and show it in `status` and `doctor` (D7); an absent field shows as not recorded.
- [ ] 3.2 Rewrite the locale section of `docs/known-gaps.md`: default, override, the SSH change with its `[env] forward = ["LANG"]` remedy, and the host-data caveat.

## 4. Linux (needs a Linux host)

- [ ] 4.1 Implement the Linux check of D3: collect `PT_INTERP` of ELF files on the provider's `PATH` entries, identify glibc by the version string in the `libc.so.6` beside each interpreter (read, never executed), musl by its loader name; unit tests with fixture ELF headers.
- [ ] 4.2 Parse the locale-archive name table (glibc `locarchive.h`) and `LOCPATH/<name>`; unit tests with a fixture archive.
- [ ] 4.3 Measure on a Linux host: a nix closure with glibc ≥ 2.35 (default applies), one with `LOCALE_ARCHIVE` and an `en_US.UTF-8` override, a pixi environment on the host's glibc (and whether the host archive under `/usr/lib/locale` is visible in the view), and a closure whose glibc is older than 2.35 (one warning). Revise D3 with what they show.

## 5. Verification

- [ ] 5.1 macOS e2e, guarded on `policy::backend_supported()`: default `LANG=C.UTF-8` in `exec`, `ssh` and a hook; `perl -e 1` prints no locale warning; an override that loads; an override that doesn't fails `up` with exit 2; the host's `LANG` doesn't arrive; an SSH client's `LANG` is ignored.
- [ ] 5.2 Boundary: a read of `/usr/share/locale/C.UTF-8/LC_CTYPE` is permitted and a write under `/usr/share/locale` and a listing of `/usr/share/i18n` are denied, on macOS; on Linux, no grant is added.
- [ ] 5.3 Run the CI commands from AGENTS.md, grep the test output for `skipping`, and report OS, backend, provider rows and skips.
- [ ] 5.4 `openspec validate add-session-locale --type change --strict` and `openspec validate add-mvp-core --type change --strict`.
