# Change: add-worktree-gitdir-grant

## Why

A linked git worktree (`git worktree add`) keeps its repository data outside
its own directory. Its `.git` is a file whose `gitdir:` points into the main
checkout's `.git/worktrees/<name>`, and that directory points on to the shared
`.git`. A sandbox sees only its project root, so `git status` inside a
worktree's sandbox exits 128 (measured on macOS ARM64, Seatbelt, git 2.55.0;
`docs/known-gaps.md`). `remove-manifest-filesystem` D10 recorded this
regression and left it to its own decision. Worktrees are the arrangement
devcroft itself recommends for parallel work (one worktree per sandbox,
`docs/decisions.md`). An external compatibility review of real agent sessions
(2026-12-10) found the largest project worked mostly inside a linked worktree,
with 427 `git worktree` commands in two weeks. Today the only workaround is a
full clone or running `git` on the host.

The fix must not reopen what `remove-manifest-filesystem` closed: a
repository naming a host path that devcroft then grants. The `.git` file is
repository content, so devcroft can't trust what it says on its own.

## What Changes

- **A derived grant, never a named one.** At `up`, when the project root's
  `.git` is a regular file (not a symlink) naming a gitdir, devcroft derives
  the main repository's git directory from it and grants the parts a worktree
  needs. No manifest key, flag or user-configuration key names the path. The
  grant carries a new origin, `git:worktree`, and shows in `policy --render`,
  `why`, `status` and `doctor`.
- **Proved by a back-link the repository can't forge.** The grant is made
  only when the host-side files git wrote agree with the worktree:
  `<gitdir>/gitdir` names this worktree's `.git` file, `<gitdir>/commondir`
  resolves to the directory that contains `worktrees/<name>`, and the gitdir
  is `<common>/worktrees/<name>`. Those files live outside the project root,
  so content inside the worktree can't make them agree. Otherwise devcroft
  grants nothing, and `up` succeeds with exactly one warning that names the
  path and the check that failed. That is today's behavior plus the reason,
  so a worktree whose main checkout moved doesn't stop starting.
- **Narrow grants.** Read-write: `<common>/objects`, `<common>/refs`,
  `<common>/logs` and `<common>/worktrees/<name>`. Read-only: the rest of
  `<common>`, including `config`, `hooks/`, `info/` and `packed-refs`. A
  sandbox can commit, branch, stash and fetch from its worktree. It can't
  plant a hook or a config key that the host's git would run in the main
  checkout.
- **Degradation surfaced once.** Commands that rewrite files at the root of
  the shared `.git` fail inside the sandbox: deleting a packed branch,
  `git gc`, `git pack-refs`, `git config` writes to the repository config,
  and `git worktree add` or `prune`. `up` prints exactly one warning that
  names the aspect, the reason and the fallback (run them on the host).
- **Baseline denials still win.** The derived paths go through the
  effective-grant check (`remove-manifest-filesystem` D11). A gitdir that
  equals, contains or lies inside a baseline-denied path fails `up`.
- **Recorded in `Meta`.** `up` stores the derived paths, so `policy --render`,
  `why` and `status` show the grant without re-deriving it.

Not in scope: submodule gitdirs (`.git/modules/`), a `.git` file above the
project root, sibling repositories, and any general host-path grant. Fleet
uses clones (`fleet:clone`) and is unaffected.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `policy`: a new requirement for the derived `git:worktree` grant, its
  validation, its read-only root, and its surfacing. The base spec is in
  `openspec/changes/add-mvp-core/specs/policy/spec.md`.

## Impact

- Code: `src/policy/mod.rs` (new `Origin::GitWorktree`, a `with_worktree_gitdir`
  composition step), `src/policy/capability_set.rs` (overlap layer),
  `src/policy/why.rs`, a new `src/git_worktree.rs` (derivation and checks),
  `src/lifecycle/up.rs` and `Meta` (derive, store, warn),
  `src/bin/devcroft.rs` (`policy --render` composition from `Meta`).
- Docs: `docs/invariants.md` origin table, `docs/known-gaps.md` (close the
  worktree gap, record the remaining degradation), `docs/decisions.md` (why a
  derived grant doesn't contradict "why a project can't grant a host path"),
  `README.md` worktree sentence.
- Other changes: `remove-manifest-filesystem` D10 and task 1.3 now point
  here. `add-runtime-git-history` leaves the runtime `git` out of a worktree
  whose gitdir is unreachable; after this change that case is narrower.
- No new dependency, no new command or flag.
