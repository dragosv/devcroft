## 0. Gates and measurement (before any code)

- [ ] 0.1 Collect the agents half of the option corpus (`add-own-userland` 5.1): one `DEVCROFT_LOG_EXECS` run per agent sample, then `scripts/exec-corpus.py`. Do the same for the build samples (`pixi-go-sample`, `nix-go-sample`, and the mise and flox samples), building each in a repository with `git` declared in the environment, so that tools that probe for `git` call it. Extract every `git` invocation, replace D2's candidate table with the measured one, and record it in `design.md`. Owner task for the agents: it needs each agent's credentials.
- [ ] 0.2 Measure whether nix, devbox, devenv and flox environments supply `git` without declaring it, on macOS arm64 and Linux aarch64. Add the result to `docs/base-runtime.md`.
- [ ] 0.3 From the same corpus runs, record per agent in `docs/agents.md` how it detects `git` (`--version`, `rev-parse`) and whether it writes on its own (D7.2).
- [ ] 0.4 Spike: build `gix` with the curated feature set (no network client, no credentials). Measure the stripped size and the shipped-dependency delta on both hosts, and record them in `design.md`.
- [ ] 0.5 Spike: produce `git diff -p` and `git log -p` output through `gix` and `imara-diff`, and compare with real git on the recorded repositories (D3). Record whether patch output can be made byte-identical.
- [ ] 0.6 Decide the configuration sources and environment variables (D9): for each, read, ignore with the warning, or refuse. Measure what real git reads inside a pixi sandbox on both OSes, including whether `/etc/gitconfig` is reachable. Record the decision in `design.md` and publish it with the scope.

## 1. Runtime core

- [ ] 1.1 Pin `gix` (and `gix-blame` if needed) with `=` and the curated features. Regenerate `THIRD-PARTY-LICENSES.md`. Confirm `cargo package --list` and that one binary lands on `PATH`.
- [ ] 1.2 `src/runtime/git/`: argument parser for the D2 scope. Unknown subcommand → exit 1; unknown option, before or after the subcommand → exit 129; `-c` only for the published keys and values. Every refusal carries the message the spec requires. Read and write arguments and output as bytes (`OsString`), never as `String`.
- [ ] 1.3 `dispatch_argv0`: add a `git` branch with the `SIGPIPE` disposition (D5). Add `git` to `BASE_NAMES`, bump the revision and `GENERATION` (4 and 2 if this change lands before `add-runtime-coreutils-extension`, otherwise 5 and 3), and add `git` to `materialize`.
- [ ] 1.4 Open the repository read-only: no index write, and filter drivers, textconv and external diff disabled (D4). Open it with the configuration sources task 0.6 decided (D9), and refuse with exit 128 when `gix` assigns less than full trust (D8). Implement every D11 deviation as its table says: exit 128 when the output would depend on a driver, an unimplemented output key or source, or an unpublished encoding conversion, stopping before the first byte that would differ from real git's, with the cause and the remedy on stderr. Never compare stored bytes in place of a driver, and never print a warning in place of a refusal. Implement `core.ignorecase` and `core.precomposeunicode` (D3), and commit-encoding conversion where qualification passes.
- [ ] 1.5 Implement the subcommands in the order the corpus ranks them.
- [ ] 1.6 Version line (D6).
- [ ] 1.7 At `up` (D12): when the environment supplies no `git`, check the workspace's repository before the runtime is materialized for the sandbox. Leave `git` unlinked, in both lookup forms, when its `.git` file names a gitdir outside every grant, or when real git inside the sandbox would refuse it for its owner. Print one warning naming the reason and the remedy, and record `git` as absent, with the reason, in provenance.

## 2. Qualification

- [ ] 2.1 Oracle harness: recorded repositories (D3 list, including the `ISO-8859-1` commit, plus a repository created by `git init` on macOS), real git from a nix closure, `LANG=C`, fixed `TZ`, no user config. Byte comparison of stdout plus exit status for every supported form. Drop any form that fails, and record it. For each D11 deviation, assert the table's result: exit 128, stdout a prefix of real git's, the cause named on stderr; and for `--version`, the D6 line with exit 0.
- [ ] 2.2 No-write test: snapshot the git directory before and after every harness form.
- [ ] 2.3 No-execution test: a repository with a marker-writing hook, `core.fsmonitor`, filter driver and `diff.external`. No marker after any supported form. A form whose output depends on the filter or the external diff exits 128 naming it, and the same repository with stat-clean filtered paths gives real git's output.
- [ ] 2.4 Sandbox tests on macOS and Linux: in a pixi or mise sandbox without `git`, `git log --oneline` works and `git commit` is refused. In a sandbox whose environment declares `git`, the environment's runs. Provenance records both cases in both lookup forms.
- [ ] 2.5 Repository trust (D8): record the owner the repository shows inside each sandbox and how `gix` opens it. Add a test for the case real git would call dubious ownership: exit 128, nothing on standard output.
- [ ] 2.6 Measure `status` time on a large repository (`nixpkgs` or similar) against real git. Record it.
- [ ] 2.7 `config` test: a non-native manifest granting `/usr/bin/git` is refused at layer `config`. If `remove-manifest-filesystem` has landed, the removed-section refusal covers this and the test asserts that instead.
- [ ] 2.8 Build regression (D7, gate 6): on macOS and Linux, build `pixi-go-sample` as a repository in a pixi sandbox whose environment declares Go and no `git`, before and after the runtime `git`. In a qualified state the build must succeed both times, and `go version -m` must show the same `vcs.*` settings as a build with real git. Repeat for every other probe the corpus recorded. Add the negative cases, each run without `git`, with real git and with the runtime `git`, recording all three results: a corrupt index, a modified path behind a filter driver, an unimplemented output key the probe's form depends on, a linked worktree with an unreachable gitdir, and a repository real git refuses for its owner. The last two must match the no-`git` result (D12). Publish the others in `docs/known-gaps.md`.
- [ ] 2.9 Linked worktree (D10, D12): in a sandbox whose environment declares no `git` and whose workspace is a linked worktree, `up` prints the one warning, `git` resolves to nothing in both lookup forms, provenance records it absent, and `go build` succeeds as it does without `git`. In a sandbox whose environment declares `git`, `git status` exits 128 as real git does there.

## 3. Decision and docs

- [ ] 3.1 Owner decision recorded in `docs/decisions.md`: the new component class (D1), the final scope, qualification, size, and the agent tolerance table. If rejected, implement D7's fallback warning instead and close this change.
- [ ] 3.2 `docs/base-runtime.md`: a generation row, the published scope table, the version line and the refusal contract.
- [ ] 3.3 `docs/known-gaps.md`: what the runtime `git` doesn't do (writes, network, filter drivers, any dropped forms, linked worktrees inside a sandbox), the D11 deviations and their exit status, the sandboxes where `up` leaves `git` out (D12), and the unqualified states that fail a probing build, each with the build's result and the remedy.
- [ ] 3.4 `docs/prior-art.md`: gitoxide, used as a library.
- [ ] 3.5 Run the CI commands from `AGENTS.md`. Report the OS, backend, provider rows and every `skipping` line.
- [ ] 3.6 `openspec validate add-runtime-git-history --type change --strict`.
