## ADDED Requirements

### Requirement: The runtime git reads history and nothing else
The runtime SHALL contain a `git` built on the gitoxide library, dispatched on
the basename of `argv[0]` and run in a process of its own, never inside the
keeper or the provisioning process. It SHALL support exactly the subcommands
and options the generation publishes in `docs/base-runtime.md`. The
configuration sources and environment variables it reads SHALL be published
with the scope. The binary SHALL NOT link gitoxide's network-client or
credential features.

#### Scenario: History in a pixi sandbox
- **WHEN** a pixi sandbox whose environment declares no `git` runs `git log --oneline -n 5` in a repository
- **THEN** it prints the same five lines real git prints for that repository and exits 0

### Requirement: A supported form matches real git or fails
Parity SHALL hold under these conditions: a supported form other than
`--version`, a qualified repository state, colour off and no pager. Under
them, the runtime `git`'s standard output and exit status SHALL equal real
git's for the same repository in the same sandbox, byte for byte. A qualified
repository state is one that real git reads without error in that sandbox and
in which the form's output depends on none of these:

- a program real git would run (a filter driver, textconv or an external diff);
- a configuration key that the runtime `git` doesn't implement;
- a commit encoding conversion that the generation's published scope doesn't
  include.

Keys that `git init` writes by default on a supported platform SHALL be
implemented. Paths, names and messages SHALL be written as real git writes
them: as stored where real git doesn't convert them, and, for each conversion
the published scope includes, converted where real git converts a commit
message whose `encoding` header names an encoding other than the output
encoding.

Where real git fails on a repository (not a repository, an unreachable gitdir,
dubious ownership, a corrupt index), the runtime `git` SHALL fail with real
git's exit status and print nothing to standard output. Where an invocation
falls outside a qualified state, the runtime `git` SHALL exit with status 128.
Standard error SHALL name the cause, say that this is devcroft's read-only
history `git`, and name the remedy: declare `git` in the environment. It SHALL
stop at the first point where its output would differ from real git's, so what
it has written to standard output is a prefix of real git's. A warning on
standard error SHALL NOT stand in for parity. The runtime `git` SHALL NOT exit
0 with standard output that differs from real git's.

#### Scenario: Supported form compared with real git
- **WHEN** the qualification harness runs a supported form against a recorded repository
- **THEN** the runtime `git`'s standard output and exit status equal real git's, byte for byte

#### Scenario: A repository created on macOS
- **WHEN** `git status` runs on a repository that `git init` created on macOS
- **THEN** the output equals real git's, and standard error names neither `core.ignorecase` nor `core.precomposeunicode`

#### Scenario: A commit in another encoding, conversion published
- **WHEN** the generation's published scope includes converting `ISO-8859-1`, and `git log --format=%s` covers a commit whose `encoding` header is `ISO-8859-1`
- **THEN** standard output equals real git's, which is the subject converted to UTF-8

#### Scenario: A commit in another encoding, conversion not published
- **WHEN** the generation's published scope doesn't include that conversion, and the same command runs
- **THEN** it exits 128, standard output holds only the lines real git prints before that commit, and standard error names the encoding and the remedy

#### Scenario: A key that changes the output
- **WHEN** the repository's configuration sets `log.date = relative`, the published scope doesn't implement `log.date`, and `git log -n 1` runs
- **THEN** it exits 128 with nothing on standard output, and standard error names `log.date` and the remedy

#### Scenario: The same key, a form it doesn't change
- **WHEN** the same repository runs `git log -n 1 --format=%H`
- **THEN** standard output and exit status equal real git's

#### Scenario: A corrupt index
- **WHEN** the repository's index is corrupt and `git status --porcelain` runs
- **THEN** it exits 128, as real git does, with nothing on standard output

### Requirement: Everything outside the scope is refused explicitly
A subcommand outside the published scope SHALL exit with status 1. An option
outside the scope of a supported subcommand, or a global option outside the
scope before the subcommand, SHALL exit with status 129. `-c key=value` SHALL
be accepted only for a published key whose given value is the runtime `git`'s
fixed behaviour, and refused with status 129 otherwise. In each case, standard
error SHALL say that this is devcroft's read-only history `git`, name the
runtime generation, and name the remedy: declare `git` in the environment. The
runtime `git` SHALL NOT ignore an unsupported option or approximate its
behaviour.

#### Scenario: A write is refused
- **WHEN** an agent in a sandbox using the runtime `git` runs `git commit -am msg`
- **THEN** it exits with status 1, the repository is unchanged, and standard error names the read-only runtime `git` and the remedy

#### Scenario: An unsupported option is refused
- **WHEN** `git log --graph` is run and `--graph` is not in the published scope
- **THEN** it exits with status 129 and prints nothing to standard output

#### Scenario: An unsupported global option is refused
- **WHEN** `git --git-dir=/x log` or `git -c color.ui=always log` is run
- **THEN** it exits with status 129 and prints nothing to standard output

### Requirement: A build that works without git keeps working where the runtime git can serve it
Where a sandbox's environment supplies no `git`, a tool that works today
without `git` SHALL NOT fail because the runtime `git` is on `PATH`, in a
qualified repository state. Every form such a tool runs once it finds `git`,
as the option corpus records it over the build samples, SHALL be in the
published scope, or the runtime `git` SHALL NOT ship.

At `up`, devcroft SHALL leave the runtime `git` out of a sandbox when it can
tell that the runtime `git` can't serve the workspace's repository. That's the
case for a workspace whose `.git` file names a gitdir outside every grant, as
a linked worktree's does, and for a repository that real git would refuse for
its ownership inside the sandbox. Then `git` SHALL resolve to nothing in that
sandbox, by name and in both lookup forms, as it does without the runtime
`git`. `up` SHALL print exactly one warning that names the reason, says that
`git` resolves to nothing in this sandbox, and names the remedy. Provenance
SHALL record `git` as absent, with the reason. The decision is taken once, at
`up`, like the rest of the environment.

A repository state that arises after `up` and isn't qualified, such as a
corrupt index or a modified path behind a filter driver, makes the runtime
`git` fail as the parity requirement says. A build that probes for `git` then
fails as it would with real git or with that refusal. `docs/known-gaps.md`
SHALL list each such state with the build's result and the remedies:
`-buildvcs=false` for Go, or declare `git`.

#### Scenario: Go stamps the revision
- **WHEN** a pixi sandbox whose environment declares Go and no `git` runs `go build` with the default `-buildvcs` in a repository in a qualified state
- **THEN** the build succeeds, and `go version -m` on the result shows the same `vcs.revision`, `vcs.time` and `vcs.modified` that a build with real git shows

#### Scenario: A linked worktree's sandbox
- **WHEN** a sandbox whose environment declares no `git` is brought up on a linked worktree whose gitdir lies outside every grant
- **THEN** `up` prints one warning naming the unreachable gitdir and the remedy
- **AND** `git`, `/bin/git` and `/usr/bin/git` resolve to nothing, provenance records `git` as absent with that reason, and `go build` succeeds without VCS stamping, as it does without the runtime `git`

#### Scenario: A repository real git would refuse for its owner
- **WHEN** a sandbox whose environment declares no `git` is brought up on a repository that real git, inside that sandbox, refuses as dubious ownership
- **THEN** `up` prints one warning naming the ownership refusal, and `git` resolves to nothing in that sandbox

#### Scenario: A corrupt index after up
- **WHEN** a pixi sandbox with Go and the runtime `git` is up, the repository's index is then corrupted, and `go build` runs
- **THEN** the runtime `git status --porcelain` exits 128 as real git does, the build fails as it does with real git, and `docs/known-gaps.md` lists the case with `-buildvcs=false`

### Requirement: Repository ownership is checked as real git checks it
When real git would refuse a repository with "detected dubious ownership", the
runtime `git` SHALL exit with status 128 and print nothing to standard output.
It SHALL NOT open the repository with reduced trust and succeed.

#### Scenario: A repository owned by another user
- **WHEN** the runtime `git log` runs on a repository whose owner differs from the current user, with no `safe.directory` that allows it in any source the runtime `git` reads
- **THEN** it exits with status 128, as real git does

### Requirement: The runtime git never executes and never writes
The runtime `git` SHALL NOT execute any program: no hooks, filter or process
drivers, textconv, external diff, fsmonitor, pager, editor, credential helper
or `ssh`. It SHALL NOT create, modify or delete any file in the repository or
its git directory, the index included. When a supported form's output would
depend on a filter driver, textconv or external diff that real git would run,
the runtime `git` SHALL NOT run it. It SHALL refuse as the parity requirement
says, and standard error SHALL name the driver and say why it wasn't run. A
path whose comparison needs no driver, such as a stat-clean index entry,
SHALL NOT trigger the refusal.

#### Scenario: A configured fsmonitor is not run
- **WHEN** the repository's `.git/config` sets `core.fsmonitor` to a script that writes a marker, and the runtime `git status` runs
- **THEN** no marker is written and the git directory's contents are unchanged

#### Scenario: A modified LFS-filtered path
- **WHEN** `git diff` covers a single modified path whose attributes name `filter=lfs`
- **THEN** it exits 128 with nothing on standard output, standard error names the `lfs` driver and the remedy, and no `git-lfs` process starts

#### Scenario: Unmodified LFS-filtered paths
- **WHEN** `git status --porcelain` runs in a repository whose `filter=lfs` paths all have stat-clean index entries
- **THEN** its standard output and exit status equal real git's, and no `git-lfs` process starts

### Requirement: The environment's git takes precedence
`git` SHALL be a base name, with lookup forms `/bin/git` and `/usr/bin/git`.
A sandbox whose environment supplies `git` SHALL run that `git` by name and by
absolute path. The runtime `git` SHALL be reached only where the environment
supplies none and `up` didn't leave it out. Provenance SHALL record which one
each lookup form resolves to, or that `git` is absent and why. No manifest
SHALL obtain the host's `git`. After `remove-manifest-filesystem`, a manifest
can grant no host path at all. Until that change lands, a grant of a host
`git` under a host `bin` directory SHALL be refused for a non-native sandbox,
at layer `config` (`HostToolGrant`).

#### Scenario: A devenv project that declares git
- **WHEN** a devenv sandbox whose environment declares `git` runs `git --version`
- **THEN** the closure's git runs, and `git` records `closure:` in both lookup forms

#### Scenario: Provenance names the runtime git
- **WHEN** `policy --render` runs for a mise sandbox whose environment has no `git`, on a repository the runtime `git` can serve
- **THEN** `git` and `/usr/bin/git` record `runtime:gen-N`

### Requirement: The runtime git does not impersonate a git release
`git --version` SHALL print a line that starts with `git version`, does not
name any real git release, and names the runtime generation, read-only mode
and gitoxide version. It SHALL exit 0. Its exact format SHALL be published in
`docs/base-runtime.md`. This form is excluded from the parity requirement: its
output differs from real git's by design.

#### Scenario: Version is honest
- **WHEN** `git --version` runs the runtime `git`
- **THEN** the output names devcroft's runtime generation and read-only mode, contains no real git release number, and the exit status is 0
