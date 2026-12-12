## Context

A linked worktree has three pieces of git state, measured on macOS ARM64 with
git 2.55.0 (2026-12-12, a throwaway repository):

```text
wt1/.git                          "gitdir: /…/main/.git/worktrees/wt1"   (in the project root)
main/.git/worktrees/wt1/gitdir    "/…/wt1/.git"                          (back-link, host side)
main/.git/worktrees/wt1/commondir "../.."                                (host side)
```

A commit made from `wt1` wrote only these paths in `main/.git`:
`objects/…`, `refs/heads/wt1`, `logs/refs/heads/wt1` and
`worktrees/wt1/{HEAD,ORIG_HEAD,index,COMMIT_EDITMSG,logs/HEAD}`. A fetch
wrote `objects/` and `worktrees/wt1/FETCH_HEAD`. Deleting a branch after
`git pack-refs --all` rewrote `packed-refs` and `config` at the root of
`main/.git`.

Today `compile` grants `.` with origin `workspace`, and nothing grants the
gitdir, so `git status` exits 128 (`docs/known-gaps.md`,
`remove-manifest-filesystem` task 1.3). The same task measured that a read or
read-write grant of the gitdir makes it exit 0. `remove-manifest-filesystem`
D10 recorded the gap and left it to its own decision. `docs/decisions.md`
("Why a project can't grant a host path") names the property any fix must
keep: a project manifest must not grant ambient host directories.

Grants are composed after `compile` by builder steps (`with_brew_prefix`,
`with_macos_sdk_grant`). `up` and `policy --render` both compose, the latter
from values stored in `Meta`. The effective-grant check (D11 of
`remove-manifest-filesystem`) runs on the composed policy before any keeper
applies it.

## Goals / Non-Goals

**Goals:**

- `git` from the project's environment works in a linked worktree's sandbox
  for the everyday forms: status, diff, log, add, commit, branch, switch,
  stash, fetch, merge and rebase within the worktree.
- No path enters the policy because repository content named it.
- The main checkout's hooks and configuration stay out of the sandbox's
  reach for writing.
- Every derived path is visible in `policy --render`, `why`, `status` and
  `doctor`, with origin `git:worktree`.

**Non-Goals:**

- Submodule gitdirs (`.git/modules/<name>`), which have no comparable
  back-link.
- A `.git` file or directory above the project root (project root is a
  subdirectory of a checkout).
- Sibling repositories, or any configurable host-path grant.
- Commands that rewrite the root of the shared git directory (D4).
- Fleet, which clones (`fleet:clone`) and never sees a linked worktree.

## Decisions

**D1. A derived grant doesn't contradict "why a project can't grant a host
path".** That decision rejects a manifest that *names* a host path, because
then every checked-out repository is a request for host access. Here the
repository names a path, but the path is granted only if host-side files that
git wrote outside the project root agree (D2). The repository can propose and
cannot prove. This is the same shape as `[ssh] forward_agent`, the one
manifest key that yields a host grant: the path comes from the caller's side,
not from the manifest. The decisions entry gets a paragraph saying so.

*Alternatives.* A user-configuration allowlist of repositories names host
paths, which is the general option the decision refuses. Copying the gitdir
into the sandbox diverges from the host repository and loses commits. Setting
`GIT_DIR`/`GIT_COMMON_DIR` to a copy has the same problem.

**D2. Derivation and the back-link proof.** At `up`, before composition:

1. `lstat(<root>/.git)`. A directory means an ordinary repository, and
   nothing is derived. A missing entry means nothing is derived. A symlink or
   any other type is a failed check (D5).
2. Read the file, at most 4 KiB. It must be one line, `gitdir: <path>`. A
   relative path resolves against the project root. Canonicalize it to `G`.
3. `G` must be a directory whose parent's file name is `worktrees`. Let
   `C0` be that parent's parent, and `N` be `G`'s file name.
4. Read `G/commondir` (one line, relative to `G` or absolute) and
   canonicalize it to `C`. `C` must equal canonical `C0`.
5. Read `G/gitdir` (one line) and canonicalize it. It must equal canonical
   `<root>/.git`. This is the back-link.
6. `C` must look like a git directory: `C/HEAD` is a file, and `C/objects`
   and `C/refs` are directories.
7. `C` and the project root must be disjoint. If `C` lies inside the root,
   the workspace grant already covers it and nothing is derived. If the root
   lies inside `C`, that is a failed check.

Every comparison is of canonical paths by component, never by string prefix.
Every read goes through `O_NOFOLLOW` on the final component, and the files
read in steps 4 and 5 must be regular files.

*Race.* `up` derives before the keeper exists, so no session of this sandbox
can change the files mid-check. Another process with host write access could
change them, but that process is outside the threat model
(`docs/threat-model.md`). Landlock binds the rule to the inode opened when the
keeper restricts itself, and Seatbelt to the canonical path. Both see the
directory the check accepted, unless a host process replaces it in between.

**D3. Narrow grants, no subtraction.** Read-write: `C/objects`, `C/refs`,
`C/logs` (only if it exists, see below) and `G`. Read-only: `C`. The
read-write rules are separate directories under a read-only parent. That
needs no subtraction of a child from a directory grant, which Landlock can't
do, so both backends enforce it the same way. The sandbox can't create,
replace or rename anything at the root of `C`, so it can't write `config`
(`core.hooksPath`, `core.fsmonitor`, filter drivers) or `hooks/`. Those are
the files through which a sandbox could make the host's git run code in the
main checkout.

`C/logs` absent means reflogs are off for the repository. devcroft never
creates it in the host repository. git then fails to create it at the
read-only root, which is a reflog write it doesn't need.

Reading `C` exposes the whole repository's objects and configuration to the
sandbox, including a credential stored in a remote URL or in
`http.extraheader`. A full clone in the workspace exposes the same, and the
known-gaps entry says so.

*Alternative.* Read-write on all of `C`. Simpler, and it removes every
degradation in D4, but it hands the sandbox `hooks/` and `config` of the main
checkout.

**D4. What fails, and the one warning.** Root rewrites fail with git's own
`Operation not permitted`: deleting or renaming a packed branch
(`packed-refs` and `config`), `git gc`, `git pack-refs`, `git maintenance`,
`git config` writes to the repository file, `git worktree add|remove|prune`,
and a fetch that updates `shallow`. `git gc --auto` after many commits prints
a warning and the command succeeds. `up` prints exactly one warning when the
grant is made:

```text
warning: git worktree: the main repository's .git root is read-only in this
sandbox (hooks and config stay out of reach); packed-ref deletes, gc and
config writes fail here, run them on the host
```

**D5. A failed check degrades, it doesn't fail `up`.** A `.git` file that
fails D2 is a worktree git can't use, which is today's state. `up` succeeds,
grants nothing, and prints exactly one warning naming the path and the step
that failed. Failing `up` would stop a worktree sandbox from starting when the
main checkout moved, which works today apart from git. No path is granted on
any failed step, so the degraded direction is the closed one.

**D6. Origin and layer.** A new `Origin::GitWorktree`, rendered
`git:worktree`, is added to `FromStr`, `Display`, the `why` explanation and
the origin table in `docs/invariants.md`. Its overlap layer is `config`: the
path came from the project, so a gitdir that overlaps a baseline-denied path
fails `up` at layer `config`. This keeps baseline denials winning, through
the D11 check that already runs on the composed policy.

**D7. Stored in `Meta`, re-derived at every `up`.** `up` records `C`, `G`
and which of the read-write directories existed in `Meta`
(`worktree_gitdir`). `policy --render`, `why` and `status` compose from
`Meta`, so they show exactly what the keeper enforces. `up --recreate` and
stale recovery derive again. A worktree removed or moved on the host is
caught at the next `up`, and a running keeper keeps the grant it started
with.

**D8. Linux.** Landlock rules are added per directory as above. `up` on
Linux may enter a mount view (`fleet::mount::Identity`). The derived paths
must be visible in it, and that is measured before the Linux row is
published. Until then, `doctor` reports the worktree grant on Linux as
unmeasured.

**D9. Other changes.** `remove-manifest-filesystem` D10 and task 1.3 point
here. `add-runtime-git-history` leaves its runtime `git` out of a worktree
whose gitdir is unreachable. With this change, that is the D5 case only, and
its design is amended to say so.

## Risks / Trade-offs

- [Two directories at guessed paths] A repository could ship a fake
  `x/worktrees/n/{gitdir,commondir}` and, once checked out at a known path,
  serve as `C` for a worktree whose `.git` names it. The grant would then
  cover a directory inside another repository's checkout. This requires the
  victim to check out both at matching absolute paths, and the target is
  repository content, not credentials. → D2 step 6 and the `.git`-shape
  checks narrow it; the risk is recorded in `docs/known-gaps.md`.
- [Branch refs of the main checkout are writable] The sandbox can move or
  delete any loose ref, including the main checkout's branch. → Same power as
  git in a full clone. Reflogs are kept in `logs/` and recover it. Recorded.
- [Credentials in the repository config are readable] → Same as a full
  clone; recorded in `docs/known-gaps.md`.
- [git versions differ in what they write at the root] → Measured with git
  2.55.0. The D4 list is checked against the environment's git in the
  e2e test, which fails if a routine command needs a root write.

## Migration Plan

None. Sandboxes pick up the grant at their next `up`. A downgrade drops it,
and git in the worktree fails as before.

## Open Questions

- Should a user be able to turn the derived grant off for one sandbox? None
  is proposed: the grant is narrow, visible and closed on failure. Adding an
  opt-out would add to the closed command surface.
