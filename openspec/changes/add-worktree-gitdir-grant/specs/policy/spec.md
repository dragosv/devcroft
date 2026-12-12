## ADDED Requirements

### Requirement: Derived linked-worktree gitdir grant
When the project root's `.git` is a regular file naming a linked worktree's
gitdir, the system SHALL grant that worktree's git state only after host-side
files outside the project root confirm it, and SHALL never grant a path
because repository content named it alone. The derived grant SHALL be
read-write on the shared git directory's `objects`, `refs` and `logs` (if
present) and on the worktree's own gitdir, and read-only on the rest of the
shared git directory. Every derived rule SHALL carry origin `git:worktree`.

#### Scenario: A linked worktree whose back-link matches
- **WHEN** `<root>/.git` contains `gitdir: <G>`
- **AND** `<G>` is `<C>/worktrees/<name>`, `<G>/commondir` resolves to `<C>`,
  and `<G>/gitdir` resolves to `<root>/.git`
- **THEN** `up` grants `<C>/objects`, `<C>/refs`, `<C>/logs` and `<G>`
  read-write and `<C>` read-only, each with origin `git:worktree`
- **AND** `git status` and `git commit` from the project's environment
  succeed inside the sandbox

#### Scenario: The back-link names another directory
- **WHEN** `<root>/.git` names a gitdir whose `gitdir` file does not resolve
  to `<root>/.git`
- **THEN** no path is granted with origin `git:worktree`
- **AND** `up` succeeds and prints exactly one warning naming the gitdir and
  the failed check

#### Scenario: The `.git` entry is a symlink
- **WHEN** `<root>/.git` is a symlink
- **THEN** no path is granted with origin `git:worktree` and `up` prints
  exactly one warning naming the path

#### Scenario: An ordinary repository
- **WHEN** `<root>/.git` is a directory or is absent
- **THEN** nothing is derived and no `git:worktree` warning is printed

#### Scenario: The main repository's hooks and config stay unwritable
- **WHEN** a sandbox holds a `git:worktree` grant
- **THEN** creating, replacing or renaming any entry directly inside `<C>`,
  including `<C>/config` and `<C>/hooks`, is denied
- **AND** reading `<C>/config` is permitted

#### Scenario: The derived gitdir overlaps a baseline denial
- **WHEN** the derived shared git directory equals, contains or lies inside a
  baseline-denied path
- **THEN** `up` fails at layer `config` and names the grant, its canonical
  path, origin `git:worktree` and the denied path

### Requirement: Worktree grant inspectability and degradation
The system SHALL show every `git:worktree` rule in `policy --render`, `why`
and `status` exactly as the keeper enforces it, from the values recorded at
`up`. When the grant is made, `up` SHALL print exactly one warning naming the
aspect (the main repository's `.git` root is read-only), the reason (its
hooks and config stay out of reach) and the fallback (run root-rewriting git
commands on the host).

#### Scenario: Render shows the derived rules
- **WHEN** a sandbox was brought up in a linked worktree with a matching
  back-link
- **THEN** `policy --render` lists each derived path with origin
  `git:worktree`
- **AND** `why read <C>/config` reports it permitted by origin `git:worktree`

#### Scenario: One warning for the read-only root
- **WHEN** `up` makes a `git:worktree` grant
- **THEN** it prints exactly one warning naming the read-only `.git` root,
  the reason and the host fallback
