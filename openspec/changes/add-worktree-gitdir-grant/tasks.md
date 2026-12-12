## 0. Measurement (before code)

- [ ] 0.1 Inside a linked worktree's sandbox, with the gitdir granted as D3 describes (a temporary test seam, not shipped), run status, diff, log, add, commit, branch, switch, stash, fetch from a local remote, merge and rebase from the environment's git. Record which succeed. Confirm the D4 failures (packed-ref delete, gc, pack-refs, config write, worktree add/prune) on macOS arm64. Record git's version and replace the D4 list with the measured one.
- [ ] 0.2 Same measurement on Linux (Landlock), including whether the derived paths are visible in the `up` mount view (D8). Owner or CI task: needs a Linux host.

## 1. Derivation

- [ ] 1.1 `src/git_worktree.rs`: `derive(root) -> Derivation`, which returns not-a-worktree, a grant (`common`, `gitdir`, existing read-write directories) or a failed check (path and step). Implement the D2 steps in order: `lstat` and type, a 4 KiB bound on reads, `O_NOFOLLOW` on final components, one-line parsing, canonicalization, comparison by component, the git-directory shape check, and disjointness from the root.
- [ ] 1.2 Unit tests, one per D2 step: an ordinary repository, a missing `.git`, a `.git` symlink, an oversized or malformed `.git`, a gitdir not under `worktrees/`, a `commondir` mismatch, a back-link naming another worktree, a back-link that is a symlink, a common dir without `objects`, a common dir inside the root (nothing derived), the root inside the common dir, relative and absolute `gitdir:` lines, and `/tmp` versus `/private/tmp` on macOS.

## 2. Policy

- [ ] 2.1 `Origin::GitWorktree` (`git:worktree`) in `FromStr`, `Display` and `why`. Overlap layer `config` in `capability_set.rs` (D6).
- [ ] 2.2 `CompiledPolicy::with_worktree_gitdir`: read-only `C`, read-write `objects`, `refs`, `logs` (when present) and `G`. A render test and a `why` test.
- [ ] 2.3 Add the origin to the table in `docs/invariants.md`.

## 3. Lifecycle

- [ ] 3.1 `up`: derive before composition and store the result in `Meta` (`worktree_gitdir`, serde default for older state). Compose the grant. Print the D4 warning on a grant and the D5 warning on a failed check, each exactly once. Re-derive on `--recreate` and in stale recovery.
- [ ] 3.2 `policy --render`, `why`, `status` and `doctor` compose from `Meta`, so they match the keeper. `doctor` marks the Linux row unmeasured until 0.2 is done.

## 4. Tests

- [ ] 4.1 e2e, macOS (`DEVCROFT_TEST_PROVIDER=test`, with git from the environment): in a linked worktree, `git status` and `git commit` succeed. Writing `<C>/config`, creating `<C>/hooks/pre-commit`, and renaming a file into the root of `<C>` are each denied. Reading `<C>/config` is permitted as the control. The main checkout's `HEAD` is unchanged.
- [ ] 4.2 e2e: a forged `.git` whose back-link doesn't match grants nothing. `up` succeeds with one warning, and reading the named directory is denied.
- [ ] 4.3 e2e: the derived shared directory under a baseline-denied path fails `up` at layer `config` (exit 2) and names origin `git:worktree`.
- [ ] 4.4 The same e2e rows on Linux. Owner or CI task.

## 5. Documents and other changes

- [ ] 5.1 `docs/known-gaps.md`: replace the "Linked git worktrees cannot reach…" section with what works, what fails at the read-only root, the readable repository config, the writable loose refs, and the two-directories risk from the design.
- [ ] 5.2 `docs/decisions.md`: under "Why a project can't grant a host path", add the derived-grant paragraph (D1).
- [ ] 5.3 `README.md`: rewrite the worktree sentence. Check it against the code.
- [ ] 5.4 Amend `remove-manifest-filesystem` D10 and task 1.3 to point to this change.
- [ ] 5.5 Amend `add-runtime-git-history` (proposal and D12, task 1.7): the unreachable-gitdir case is now only a failed D2 check.
- [ ] 5.6 `openspec validate add-worktree-gitdir-grant --type change --strict`, then validate each amended change.
