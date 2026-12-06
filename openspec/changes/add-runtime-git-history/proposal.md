# Change: add-runtime-git-history

## Why

Coding agents read a repository's history: `git log`, `git show`,
`git diff`, `git blame`, `git status`. In flox, mise and pixi sandboxes, and in
any environment that does not declare `git`, `git` is absent, and the host's
`/usr/bin/git` is refused by design (`docs/decisions.md`). So a project must
declare `git` only so that an agent can read history. That is the same kind of
declaration `add-own-userland` removed for coreutils.

Reading history needs no network, no credentials and no writes to `.git`. A
read-only implementation can also be safer than real git inside a sandbox.
Real git runs code the repository controls during routine read commands:
`core.fsmonitor`, clean/smudge filter drivers, `diff.external`, textconv and
the pager. A history reader built on the gitoxide library (`gix`, MIT OR
Apache-2.0, 0.91.0, `rust-version` 1.95) can run none of them.

## What Changes

- **A runtime `git`, read-only.** A `git` applet in the runtime, linked into
  `devcroft`, dispatched on `argv[0]` in a process of its own, built on `gix`
  with no network or credential features. It supports a fixed set of history
  subcommands and options, listed in the design and fixed per generation. On
  a qualified repository state its standard output and exit status match real
  git's for those forms. Outside one it exits 128 and names the cause. It
  never exits 0 with output real git wouldn't produce (design D11).
- **Explicit refusal.** Every other subcommand or option (`commit`, `add`,
  `checkout`, `fetch`, `push`, `-c` with an unpublished key, `--color=always`, ...) fails with git's
  exit code for that class. The message says this is devcroft's read-only
  history git, at which generation, and how to get full git: declare `git` in
  the environment.
- **The project wins.** An environment that supplies `git` always runs its
  own, by name and by absolute path (rule B). The runtime `git` is reached only
  where the environment is silent. `git` becomes a base name (next revision),
  so provenance records it in every sandbox.
- **Never executes, never writes.** The runtime `git` runs no hooks, filter
  drivers, textconv, external diff, fsmonitor, pager or credential helper. It
  never writes to the repository, the index included. When a form's output
  would depend on a filter driver, textconv or external diff, it refuses with
  exit 128 and names the driver, rather than compare stored bytes and print a
  different answer.
- **Honest version.** `git --version` does not claim a real git version.
- **Qualified against real git.** The supported forms are compared with real
  git's output on recorded repositories, and the results are published.
- **No build regresses where the runtime `git` can serve the repository.**
  Some build tools skip VCS work when `git` is missing and fail when it is
  present but fails. `go build` with the default `-buildvcs=auto` is the
  measured case. Every form such a tool runs is in the scope and matches real
  git, or the change doesn't ship. A faithful `git` still fails where real git
  fails, so at `up` devcroft leaves the runtime `git` out of a sandbox whose
  repository it can tell it can't serve: a linked worktree with an unreachable
  gitdir, or a repository real git would refuse for its owner. Other states
  that arise later, such as a corrupt index, are published with their remedy
  (design D12).
- **Gated on evidence.** The supported set is confirmed or replaced by the
  option corpus (`add-own-userland` 5.1, collected with `DEVCROFT_LOG_EXECS`)
  over the agent samples and the build samples, before implementation starts.
  Admission is a recorded owner decision, with a new generation (4 if this
  change lands before `add-runtime-coreutils-extension`, otherwise 5).

## Capabilities

### New Capabilities
- (none)

### Modified Capabilities
- `base-runtime` (defined by `add-own-userland`): adds the runtime `git`, its
  read-only and no-execution guarantees, its fixed scope, parity conditions and
  refusal contract, `git` as a base name, and the cases where `up` leaves it
  out of a sandbox.

## Impact

- `Cargo.toml`: `gix` (a curated feature set: no `blocking-network-client`, no
  `async-network-client`, no `credentials`), and `gix-blame` if `gix` does not
  re-export it. This changes `Cargo.lock`, so `THIRD-PARTY-LICENSES.md` must be
  regenerated. Size and dependency count are not measured yet; they are
  measured before the decision.
- A new module, `src/runtime/git/`: argument parsing, subcommands and output
  formatting. This is devcroft-owned code, unlike the uutils applets, which are
  upstream entry points (design D1).
- `src/runtime/applets.rs` (`dispatch_argv0`), `src/runtime/mod.rs`
  (`GENERATION`, `BASE_NAMES`, revision).
- `src/lifecycle/up.rs` and the runtime's per-sandbox materialization: the
  check at `up` that leaves `git` out of a sandbox, its warning, and its
  provenance record (design D12).
- `src/runtime/namespace.rs`, `redirect.rs`, `provenance.rs`,
  `src/config/validate.rs`: these follow `BASE_NAMES`. Until
  `remove-manifest-filesystem` lands, a manifest grant of `/usr/bin/git` to a
  non-native sandbox becomes a `config` refusal instead of a backend denial.
  After it, no manifest can grant a host path at all.
- `docs/base-runtime.md`, `docs/agents.md` (which agents tolerate a read-only
  `git`), `docs/known-gaps.md`, `docs/decisions.md`, `docs/prior-art.md`.
- Tests: a qualification harness that uses real git as the oracle, plus
  sandbox tests on macOS and Linux.
