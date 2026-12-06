## Context

The runtime (`add-own-userland`, `embed-brush-runtime`) fills a sandbox's
`PATH` where the environment is silent. It holds uutils applets and brush's
`sh`, all linked into `devcroft` and dispatched on `argv[0]`. The host's
`/usr/bin/git` is never granted to a non-native sandbox
(`docs/decisions.md`). So in flox, mise and pixi, and in any environment that
does not declare `git`, there is no `git`. Whether nix, devbox and devenv
environments supply `git` without a declaration has **not been measured**:
`docs/base-runtime.md` does not list it. Task 0.2 measures it.

The owner's scope (2026-12-03): **history only**. No push or fetch; no
network, credentials or remote configuration.

What agents actually run through `git` is **not in the repository**. The
agents half of the option corpus (`add-own-userland` 5.1) is collected with
`DEVCROFT_LOG_EXECS` and `scripts/exec-corpus.py` (`docs/agents.md`), and needs
one logged run per agent, with that agent's credentials. The scope in D2 is a
candidate list written from general knowledge, not a measurement. The corpus
replaces it before implementation starts (task 0.1).

Not every caller of `git` is an agent. Some build tools probe for `git` and
behave differently once they find one. Go is measured from its source (Go
1.26.1, `cmd/go/internal/vcs/vcs.go` and `cmd/go/internal/load/pkg.go`): with
the default `-buildvcs=auto`, `go build` in a repository skips VCS stamping
when `git` isn't on `PATH`. When `git` is found, it runs `git status
--porcelain` and `git -c log.showsignature=false log -1 --format=%H:%ct`, and
a failure of either fails the build (`error obtaining VCS status`). A partial
`git` can therefore break a build that works today without one (D7, gate 6).

Verified on crates.io (2026-12-03): `gix` 0.91.0, MIT OR Apache-2.0,
`rust-version` 1.95 (devcroft's); `gix-blame` 0.21.0.

## Goals / Non-Goals

**Goals:**
- An agent can read history in any sandbox without the project declaring
  `git`.
- Reading history executes no repository-controlled program and writes
  nothing.
- Each supported form is byte-identical to real git on a qualified repository
  state, and fails with 128 outside one. It is never approximated, and a
  warning never stands in for identical output (D11).
- A build that works without `git` keeps working wherever the runtime `git`
  can serve the repository. Where `up` can tell that it can't, `git` stays
  absent, as it is today (D12).

**Non-Goals:**
- Writes of any kind: `commit`, `add`, `checkout`, `switch`, `reset`, `stash`,
  `merge`, `rebase`, `tag`, `branch -d`, `config` writes, `gc`.
- `fetch`, `pull`, `push`, `clone`, `remote` and anything else that touches
  the network or credentials.
- Interactive features: pager, colour, editor, `add -p`.
- Replacing a `git` the environment supplies. Rule B is unchanged.
- A security claim. The runtime `git` sits under the same boundary as
  everything else. "Never executes" narrows what reading history can trigger;
  it is not a sandbox of its own.

## Decisions

### D1. A devcroft-owned front-end on an upstream library: a new component class
Every applet so far is an upstream entry point, run as upstream ships it.
`git` cannot be: gitoxide's own binaries (`gix`, `ein`) have different
subcommands and output and do not aim to be compatible with git. So the
argument parser, the subcommands and the output formatting are devcroft
code, in `src/runtime/git/`, over the `gix` library. This is the first
runtime component devcroft writes itself, and the decision record says so.

Alternatives:
- **gitoxide's `gix` binary under the name `git`.** Rejected. Its interface is
  not git's, so agents would fail on their first command.
- **Real git linked in.** Rejected. It is C under GPL-2.0, and devcroft is
  Apache-2.0.
- **Real git as a separate pinned binary in the runtime artifact**
  (`pin-runtime-artifact-binary`). Rejected for this change. It ships a tool,
  not a technique; it needs a build per target; and real git runs
  repository-controlled programs during read commands, which is what this
  change removes. Revisit if agents prove to need writes that the environment
  route can't serve.
- **No runtime git; warn at `up` when a repository has no `git`.** This is
  still the fallback if the corpus or qualification fails (D7).

### D2. Scope: a candidate list, fixed per generation
Global options: `-C <dir>`, `--no-pager` (a no-op), `--version`, `--help`.
Any other option before the subcommand exits 129, as real git does for an
unknown option. `-c key=value` is refused, except for a published key whose
given value is what the runtime `git` always does. The first such key is
`log.showsignature=false`: the runtime `git` never shows signatures, and Go
passes it (Context).

| Subcommand | Candidate options |
|---|---|
| `rev-parse` | `HEAD`, `<rev>`, `--short`, `--abbrev-ref HEAD`, `--show-toplevel`, `--is-inside-work-tree`, `--git-dir`, `--verify` |
| `status` | bare, `--porcelain` (v1), `--short`, `-b`, `-uno` |
| `log` | `-n N`/`-N`, `--oneline`, `--format=`/`--pretty=format:` (`%H %h %s %an %ae %ad %ar %ct %b`), `-p`, `--stat`, `--name-only`, `--name-status`, `--author=`, `--grep=`, `--since=`, `--until=`, `--follow`, `<rev-range>`, `-- <paths>` |
| `show` | `<rev>`, `<rev>:<path>`, `--stat`, `--name-only`, `--format=` |
| `diff` | worktree, `--cached`/`--staged`, `<a> <b>`, `<a>..<b>`, `--stat`, `--name-only`, `--name-status`, `--exit-code`, `--quiet`, `-- <paths>` |
| `blame` | `<path>`, `-L a,b`, `<rev> -- <path>` |
| `ls-files` | bare, `-- <paths>` |
| `branch` | bare (list), `--show-current`, `-a` (local and remote-tracking refs as stored) |
| `cat-file` | `-p`, `-t`, `-s`, `-e` |

The generation's final table is published in `docs/base-runtime.md`. Adding
a form later requires a new generation.

### D3. Output fidelity: real git is the oracle
The harness runs each form under real git (pinned from a nix closure) and
under the runtime `git`, on recorded repositories. These include: a linear
history, merges, renames, binary files, a non-UTF-8 author, a commit with an
`ISO-8859-1` `encoding` header, a worktree with a `.git` file, a submodule, an
LFS attribute, and an empty repository. Both
runs use `LANG=C`, a fixed `TZ` and no user config. The comparison is
byte-for-byte on standard output plus the exit status.

Known hazards, each resolved by qualification. A form that fails is dropped
from the scope, never shipped approximate:
- **Diff hunks.** git's default is Myers with its own heuristics, including
  `indent-heuristic`, which is on by default. gitoxide uses `imara-diff`. If
  `-p` output can't be made identical, `-p`, `show` patches and `diff` patches
  leave the scope, and `--stat`/`--name-*` stay if they match.
- **Rename detection** defaults (`diff.renames=true`, the 50% similarity
  threshold).
- **Dates.** `%ad`, `%ar` and the default `log` format depend on `TZ` and on
  the current time (`%ar`).
- **Configuration that changes output** (`core.abbrev`, `diff.noprefix`,
  `log.date`, `status.short`, `core.quotePath`, ...). Each key is either
  implemented, or an invocation whose output it changes exits 128 naming it
  (D11). A key that doesn't change a given invocation's output doesn't refuse
  it.
- **Configuration that `git init` writes by default.** On macOS, `git init`
  writes `core.ignorecase = true` and `core.precomposeunicode = true` into
  every repository. Both change `status`, `ls-files` and pathspec matching. A
  warning for them would print on every command on macOS, which is noise, not
  degradation. So they're implemented, or the runtime `git` doesn't ship on
  macOS. The recorded repositories include one created by `git init` on macOS.
- **Raw bytes and commit encodings.** Paths, author names and messages are
  bytes, not UTF-8, and real git writes them as stored unless a commit's
  `encoding` header names an encoding other than the output encoding
  (`i18n.logOutputEncoding`, UTF-8 by default). Then `git log` converts the
  message: the review of 2026-12-06 measured, on macOS arm64, that an
  `ISO-8859-1` message comes out in UTF-8 by default. The non-UTF-8 author checks that output without a conversion is
  written as stored. The `ISO-8859-1` commit checks the conversion. A
  conversion that passes is published with the scope. Until it does, a form
  that would print such a commit's text exits 128 at that commit (D11).

### D4. No execution, no writes
- gitoxide does not run hooks. Filter drivers, textconv and external diff
  are disabled in its pipeline configuration. Comparing stored bytes instead
  would change the result: with LFS, the working tree holds the content and
  the index holds a pointer, so a raw comparison reports a modified file where
  real git, after its clean filter, reports none. So when a form's output would
  depend on a driver, the invocation exits 128 naming the driver (D11). A
  stat-clean index entry needs no content comparison, in real git or here, so
  a repository with LFS paths that nobody modified works normally.
- The index is opened read-only and never refreshed or written back. `status`
  pays a content comparison for stat-dirty entries on every run instead of
  caching it. That is correct, and its cost is measured (task 2.6).
- The test for this requirement snapshots the git directory (paths, sizes,
  mtimes, contents) before and after every harness form and asserts equality.
  It also runs a repository with a marker-writing `core.fsmonitor`, a hook, a
  filter driver and a `diff.external`.

### D5. Dispatch and isolation
`dispatch_argv0` gains a `git` branch beside `sh`'s. The runtime `git` is not
an `Applet`, because it has no `uucore::bin!` entry. It runs in the process
started through the `git` link. It installs the same `SIGPIPE` disposition as
the applets, because `git log | head` is the common case. It exits with git's
codes: 0, 1 (an unknown subcommand, or a difference with `--exit-code`), 128
(fatal, such as "not a git repository"), 129 (usage).

### D6. Version line
`git version 0.0.0 (devcroft runtime gen-N, read-only history, gix X.Y.Z)`.
`0.0.0` keeps the `git version <dotted>` shape that tools parse, while naming
no real release. A tool that requires a minimum git version fails at its
version check, where the message is clear, not later at a write. Open
question: whether some agent refuses to start at all because of this (task
0.3).

### D7. Gates
1. The corpus exists, and D2 is replaced by what it shows (task 0.1). It
   covers the agent samples and the build samples.
2. `docs/agents.md` records, per agent, whether a read-only `git` works for
   it. Aider, for example, commits on its own and needs `--no-git` or a
   declared `git`.
3. Qualification passes for a scope still worth shipping.
4. Size and dependency cost are measured.
5. Owner decision, recorded in `docs/decisions.md`. If it is rejected, the
   fallback is D1's last alternative: one `up` warning when the project is a
   repository and `git` resolves to nothing.
6. No build that works today without `git` fails once the runtime `git` is on
   `PATH`, in a qualified repository state (D11). Go's two forms (Context) are
   in the scope and match real git, and every other probe the corpus records
   over the build samples is either in the scope or shown to tolerate a
   refusal. Where `up` can tell that the runtime `git` can't serve the
   repository, it stays absent (D12). The other unqualified states are tested
   as negative cases and published with their remedy. If the gate can't be met
   for an ordinary checkout on a platform, for example because every
   repository shows a foreign owner inside the sandbox there (task 2.5), the
   change doesn't ship on that platform.

### D8. Repository trust inside the sandbox
When the repository's owner differs from the current user and no
`safe.directory` allows it, real git refuses with "detected dubious ownership"
and exits 128. gitoxide's default is different: it opens the repository with
reduced trust and carries on. The runtime `git` follows real git: it checks
the trust `gix` assigned and exits 128 when it isn't full, never 0. Which
`safe.directory` sources it reads follows D9. On Linux the sandbox user is
`devcroft`, uid 1000, and on macOS it is the host user. Task 2.5 measures what
owner the repository shows inside each sandbox. The runtime `git` never
weakens the check to make a form work.

### D9. Configuration sources: decided before implementation
Real git reads system, global (`$HOME/.gitconfig`,
`$XDG_CONFIG_HOME/git/config`), repository and worktree configuration. It
follows `[include]` and `[includeIf]`, and it honours environment variables
such as `GIT_DIR`, `GIT_WORK_TREE`, `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_<n>`,
`GIT_CONFIG_PARAMETERS` and `GIT_ALTERNATE_OBJECT_DIRECTORIES`. `gix` reads
most of these unless it is opened isolated. The runtime `git` has no install
prefix, so "system configuration" has no natural meaning for it. Task 0.6
decides, per source and per variable, whether it is read, ignored and named in
the warning, or refused, and publishes the list with the scope. The constraints:

- each choice matches real git inside the same sandbox, or an invocation whose
  output it changes exits 128 naming the source or variable (D11);
- a source the boundary denies (for example `/etc/gitconfig` under Seatbelt)
  is treated as absent, not as an error;
- following an `[include]` widens nothing, because the process can already
  read whatever its grants cover. It is still a fidelity question, decided
  like the rest.

### D10. Linked worktrees
In a linked worktree's sandbox, the `.git` file points into the main
checkout's `.git/worktrees/`, outside the workspace, and nothing grants it
(`remove-manifest-filesystem` D10). The runtime `git` can't open that
repository any more than the environment's git can: real git exits 128 there.
A build that probes for `git` would then fail where today, with no `git`, it
succeeds. `up` sees the `.git` file and the unreachable gitdir, so it leaves
the runtime `git` out of that sandbox (D12), and Go builds without VCS
stamping, as it does today. A sandbox whose environment declares `git` gets
that `git`, which fails as real git does (Go: use `-buildvcs=false`). The
recorded worktree repository in D3 tests output on the host, where the gitdir
is reachable. The sandbox case is published in `docs/known-gaps.md`.

### D11. Parity: its conditions, and the result of every deviation
Parity holds for a supported form other than `--version`, on a qualified
repository state, with colour off and no pager. A state is qualified when real
git reads it without error in the same sandbox and the form's output depends
on no driver, unimplemented output key or unpublished encoding conversion.
Everything else has a defined result:

| Case | Result |
|---|---|
| `--version` | The D6 line, exit 0. Excluded from parity by design. |
| Real git fails (not a repository, unreachable gitdir, dubious ownership, corrupt index) | Real git's exit status, nothing on stdout. |
| Output depends on a filter driver, textconv or external diff | Exit 128, the driver named on stderr. |
| Output depends on a configuration key or source that isn't implemented | Exit 128, the key or source named on stderr. |
| A commit's `encoding` needs a conversion the scope doesn't publish | Exit 128 at that commit, the encoding named on stderr. |
| Outside the scope (subcommand, option, `-c`) | Exit 1 or 129, as the refusal requirement says. |

Each exit-128 refusal stops at the first byte that would differ from real
git's output, so what it has written to stdout is a prefix of real git's, and
it names the remedy (declare `git`). A stderr warning can explain a deviation,
but it can't correct stdout or the exit status, so no case above exits 0 with
different output. The earlier draft printed one warning and compared stored
bytes for drivers, and named ignored keys in a warning. Both exited 0 with
output real git doesn't produce.

### D12. When the runtime `git` stays out of a sandbox
A faithful runtime `git` fails wherever real git fails. Go then fails a build
that succeeds today with no `git`. The review of 2026-12-06 measured this with
a corrupt index on macOS arm64 and Go 1.27.4: `go build` exited 0 without
`git` and 1 with real git, which exited 128. Parity can't remove that, so the
build guarantee is limited to qualified states, and `up` closes the
predictable part:

- At `up`, before the runtime is materialized for the sandbox, devcroft
  checks the workspace's repository. If its `.git` is a file naming a gitdir
  outside every grant, or real git inside the sandbox would refuse the
  repository for its owner (D8, measured per platform in task 2.5), the
  runtime `git` isn't linked for that sandbox. `git` then resolves to nothing,
  by name and in both lookup forms, exactly as before this change. `up` prints
  one warning naming the reason and the remedy, and provenance records `git`
  as absent, with the reason. The check runs once, at `up`, like the rest of
  the environment, and is repeated at the next `up`.
- A state that arises after `up` (a corrupt index, a modified path behind a
  filter driver, a key set later) can't be predicted. The runtime `git` fails
  as D11 says, and a probing build fails with it. Task 2.8 tests each such
  state as a negative case, and `docs/known-gaps.md` lists it with the build's
  result and the remedies: `-buildvcs=false` for Go, or declare `git`.

The inventory stays fixed per generation. What varies per sandbox is whether
`up` links one of its names, and provenance records that.

## Risks / Trade-offs

- [A partial `git` misleads an agent more than a missing one] → Explicit
  refusals that name the remedy, the honest version line (D6), and a
  per-agent tolerance table (D7.2).
- [A tool that skips its VCS step when `git` is missing fails when `git` is
  present but partial] → Go's forms are in the scope, the build samples are in
  the corpus, and gate 6 blocks the change otherwise.
- [A tool that skips its VCS step when `git` is missing fails when `git` is
  present and faithful, on a repository real git can't read] → `up` leaves
  `git` out where it can tell (D12). The rest is published, with the remedy,
  and tested as negative cases.
- [Devcroft now owns a git CLI surface] → The scope is fixed per generation,
  and it only grows with corpus evidence. Each added form brings its own
  oracle tests.
- [`gix` is pre-1.0 and changes its API often] → It is pinned with `=`, and
  bumping it is a new generation, as uutils is.
- [Diff output can't match git] → D3: drop the patch forms and keep the rest.
- [Parsing untrusted repository data] → It is memory-safe Rust, under the
  same boundary, with no execution. That narrows what a hostile repository
  can trigger, but it is not a boundary claim (threat model unchanged).
- [Binary size] → Measured on both hosts with the curated feature set before
  the decision. No budget is set here.

## Migration Plan

Unpinned projects get the new generation at `up --recreate`. Projects pinned
to an older generation are refused, which is existing behaviour. A project
that wants full `git` declares it, which also overrides the runtime `git`.
Rollback means installing the previous binary.

## Open Questions

- Does any agent refuse to start with `git version 0.0.0`, or treat a refused
  write as fatal in a way that a missing `git` would not cause? (Corpus run.)
- Is `status` on large repositories fast enough without index refresh?
  (Task 2.6.)
- Should `grep` (`git grep`) be in scope? Agents may call it. Left to the
  corpus.
