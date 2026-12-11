## 1. Amend other active changes (spec and design text only)

- [ ] 1.1 `remove-tooling-layer`: amend the requirement "A new generation composes only the project's environment and devcroft's runtime". In a sandbox with a brew prefix, the prefix's `bin` and `sbin` come after the project's entries and before the shell directory (this change's lifecycle requirement "The prefix's place in PATH", design D7). Keep "No entry SHALL come from the user configuration" as is. Update its "PATH of a new generation" scenario, and add one for a sandbox with a prefix.
- [ ] 1.2 `prepare-v1-release` (design D11): add the `brew` applet (`install`, `uninstall`, `list`, `info`, `--version`) the origins `brew:prefix` and `brew:network`, and the manifest key `[network] brew` to the stable surface. Add the macOS and Linux brew rows to "The release gate proves the support matrix". Record that the zerobrew delivery decision (design D10) blocks the crates.io release.
- [ ] 1.3 Run `openspec validate <id> --type change --strict` for `remove-tooling-layer`, `prepare-v1-release` and this change.

## 2. Framing and decisions (lands with group 1)

- [ ] 2.1 `docs/decisions.md`: keep "Rejected: Homebrew" as a provider rejection. Add a paragraph saying that `add-brew-package-layer` offers Homebrew bottles as a personal, non-reproducible layer per sandbox, and why that doesn't meet the provider criteria and doesn't try to (design D1).
- [ ] 2.2 `openspec/config.yaml` (`context:` non-goals) and `AGENTS.md` (framing rules): reword "no non-reproducible escape hatch" and "there's no non-reproducible mode at all". The project environment always comes from a qualified provider, and a sandbox may carry one labeled personal layer (`brew`).
- [ ] 2.3 `docs/roadmap.md`: amend "1.0 — measured, not argued" to name `brew` as the one feature 1.0 adds (design D11), and the qualification it needs on both platforms (groups 6 and 7).

## 3. Prefix and policy (macOS)

- [ ] 3.1 `src/brew_prefix.rs` (exists): move the zerobrew root to `<prefix>/.zerobrew` (design D3) and add a `wipe(prefix)` that empties the prefix but keeps the owner file. Unit-test `wipe` on a prefix with links, read-only files and nested kegs.
- [ ] 3.2 `src/policy/`: add `brew:prefix` to `why --path` attribution. Test a path inside the prefix, a path in another sandbox's prefix, and the parent directory.
- [ ] 3.3 `src/lifecycle/up.rs`: on `--recreate`, call `wipe` after the old keeper has stopped and before the new keeper starts. Test that `down` and `up` keep a marker file and that recreate removes it.
- [ ] 3.4 `src/lifecycle/terminate.rs`: `rm` deletes the prefix only when its owner file names this sandbox. Test with two sandboxes, and with a prefix whose owner file names another sandbox (left alone, and reported).
- [ ] 3.5 PATH (design D7): add `<prefix>/bin` and `<prefix>/sbin` after the project's entries. Test the order, a project `jq` shadowing a prefix `jq`, and a project that exports `brew` (one warning).
- [ ] 3.6 `doctor`: list prefixes under `/opt/zb` whose owner file names no existing sandbox.

## 4. The brew applet

- [ ] 4.1 Add zerobrew (`zb_io`, `zb_core`) as an optional git dependency pinned to a revision, enabled by `research-brew`. Regenerate `THIRD-PARTY-LICENSES.md`, including Homebrew's BSD-2-Clause notice. Check that a default build doesn't compile it.
- [ ] 4.2 Add a `brew` applet to `src/runtime/applets.rs` behind `research-brew`, with a new runtime generation. Dispatch `install`, `uninstall`, `list`, `info` and `--version`. Any other subcommand exits 2 and names the set.
- [ ] 4.3 `install`: plan with zerobrew. Refuse any `InstallMethod::Source` before download, naming the formulae. Execute under the applet lock (design D6).
- [ ] 4.4 Measure brew's real host set with the proxy's denial log, including the `ghcr.io` blob redirect, and pin it as a constant in `src/brew_prefix.rs` (design D8). Record it in `docs/known-gaps.md`.
- [ ] 4.5 `src/config/`: add `[network] brew` (boolean, default `true`). Test the default, `false`, a wrong type (exit 2, naming `network.brew`), and that the key never adds a host.
- [ ] 4.6 `src/policy/`: add `Origin::BrewNetwork` (`brew:network`) to display, deserialization and the origin table in `docs/invariants.md`. Compile the pinned hosts into the domain allowlist only with a prefix and without `brew = false`, and record the result in `Meta` so `policy --render` rebuilds it. Test render, `why --host` (brew only, and brew plus manifest), a deny-default project with a prefix, and the opt-out.
- [ ] 4.7 Map zerobrew's network failures to exit 3. With `brew = false`, say that the project turned brew's network off and name the key. Otherwise, name the host that failed.
- [ ] 4.8 `uninstall`: refuse a formula with installed dependents and list them. Hold the applet lock from the dependency check to the last write.
- [ ] 4.9 `list` and `info`: read zerobrew's database and print the formulae and their versions. Write nothing.
- [ ] 4.10 `status`: show the prefix and installed formulae under a personal-layer heading that says the layer isn't restored on recreate. Record the hook runner as an install's origin when it launched it, and "unknown" otherwise (design D9).

## 5. macOS signer and verification

- [ ] 5.1 Port the signer from `spikes/zerobrew-signer/src/macho.rs` into `src/brew/macho.rs`: thin and fat files, SHA-1/SHA-256/SHA-384 CodeDirectories, writing through a copy and a rename. Unit-test with fixtures: a linker-signed binary, an ad-hoc binary with alternate CodeDirectories, a fat binary, an unsigned binary, a certificate-signed binary (refused), and a slice whose `codeLimit` moved (refused).
- [ ] 5.2 Private tool directory (design D4): `codesign` and `sw_vers` links to the runtime binary, plus logging stubs for `install_name_tool`, `otool`, `xcrun` and `cc`, set as the applet process's `PATH` only. Test that a session's `command -v codesign` finds nothing from devcroft.
- [ ] 5.3 Self-verification (design D5): after `execute`, check every Mach-O in the plan's kegs. Test with the signer replaced by one that fails, one that exits 0 without signing, and a missing one. Each must exit non-zero, name a file, and leave `brew list` unchanged. Don't execute the broken binaries.
- [ ] 5.4 Rollback: on a failed verification, a failed execution or a post-install failure, unlink the plan's kegs, remove their records and remove the kegs under the lock. Test with an error injected in a dependency: check the exit code, `brew list`, the executables on `PATH` and the outcome of a retry.
- [ ] 5.5 `ca-certificates`: replace its post-install step by writing devcroft's trust bundle into the keg's `cert.pem`. Test that `curl` from the bottle completes a real TLS request to an allowed host and refuses a certificate the bundle doesn't trust.

## 6. Qualification on macOS (blocks removing the gate)

- [ ] 6.1 Run the full brew-layer, policy and lifecycle scenarios on macOS arm64 with two providers (pixi and devenv). Report the OS, the backend, the provider rows and every skip.
- [ ] 6.2 Sample homebrew-core: install at least 50 popular CLI formulae. Record how many contain unsigned, certificate-signed or fat Mach-O files, need `install_name_tool`, or fail a post-install. Record the results in `docs/known-gaps.md`, and set the refusal list from them.
- [ ] 6.3 Check that the runtime's redirect library loads in a re-signed binary and that a process it starts sees the sandbox's user (`getpwuid`, not only `$USER`).
- [ ] 6.4 Two sessions of one sandbox install at the same time. Both installs end complete and verified.

## 7. Linux

- [ ] 7.1 Decide the Linux prefix path and how the mount view binds the per-sandbox directory there (design D3). Measure the glibc floor of current bottles against the qualified hosts.
- [ ] 7.2 Run the brew-layer, policy and lifecycle scenarios on Linux arm64 and x86_64 as separate rows. If x86_64 needs a loader grant `library_grants` doesn't give today, report it and stop.
- [ ] 7.3 Until 7.2 passes, `brew` on Linux exits 3 and names the gap.

## 8. Delivery and documentation

- [ ] 8.1 Decide published `zb_*` crates or a vendored copy (design D10). With a vendored copy, add it with an anchored entry to the `include` allowlist and check `cargo package --list`. Raise `rust-version` to 1.96 in the same commit as removing the gate.
- [ ] 8.2 Remove the `research-brew` gate only after groups 6 and 7 pass.
- [ ] 8.3 Documentation:
  - `docs/invariants.md`: drop "research only" from the `brew:prefix` row.
  - `docs/threat-model.md`: what the default `brew:network` hosts open (`ghcr.io` accepts pushes with a token), and the `[network] brew = false` opt-out.
  - `docs/known-gaps.md`: the window between link and verification, the refused formats and the per-sandbox downloads.
  - `docs/prior-art.md`: the in-place ad-hoc rehash, from lld and Zig's linker.
  - `README.md`: one usage line and the `/opt/zb` prerequisite, each checked against the code.
- [ ] 8.4 `docs/implementation-log.md`: record the spike's findings (the invisible `warn!`, the link refusal, the in-place overwrite kill, the static `liblzma`) and anything in this change that turned out wrong.
