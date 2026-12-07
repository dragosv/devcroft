# The base runtime: shell and userland

The **base runtime namespace** is the shell and the basic utilities a sandbox
can run — by name through its `PATH`, and by absolute path (`/bin/sh`,
`#!/usr/bin/env`, `system()`, `popen()`). devcroft records, for every sandbox,
where each of them resolves, so you can see whether a sandbox is reproducible
at that level.

The goal this serves: every shell or utility a sandbox can execute comes from
a pinned source — the provider's lock, or (once it exists) a devcroft runtime
the project pins — and never from the host, except named exceptions. This page
documents what is recorded today. The runtime's utilities exist and are on
every sandbox's `PATH` by name and reached by absolute path, and an
environment with no shell gets the runtime's own `sh` (brush, generation 2;
`openspec/changes/embed-brush-runtime`).

## The base names (revision 2)

| Group | Names |
|---|---|
| Shell and `env` | `sh`, `env` |
| coreutils floor | `ls cat cp mv rm mkdir rmdir ln touch head tail wc sort uniq cut tr echo printf test pwd true false seq basename dirname readlink realpath stat chmod mktemp tee date id uname hostname yes sleep nohup` |
| coreutils extension | `expr nproc base64 od du install paste comm fold dd truncate printenv whoami kill sha256sum md5sum cksum` |
| Common userland | `grep sed awk find xargs diff tar gzip` |

Each name has two lookup forms:

- **By name**: the first executable of that name on the sandbox's `PATH` that
  the sandbox can see.
- **By absolute path**: `/bin/sh` for `sh`, `/usr/bin/env` for `env`, and
  `/bin/<name>` and `/usr/bin/<name>` for every other name.

The list changes only with a new revision, recorded here.

## The runtime (generation 5)

devcroft carries its own utilities, linked into the `devcroft` binary and run
when it is invoked through a link named after one of them (`ls`, `env`, ...).
They are where a sandbox's environment supplies nothing: the provider's own
executables always come first.

| Generation | Upstream | Version | Utilities |
|---|---|---|---|
| 1 | [uutils coreutils](https://github.com/uutils/coreutils) (MIT) | 0.13.0 | `env ls cat cp mv rm mkdir rmdir ln touch head tail wc sort uniq cut tr echo printf test pwd true false seq basename dirname readlink realpath stat chmod mktemp tee date id uname hostname yes sleep nohup` |
| 2 | the same, and [brush](https://github.com/reubeno/brush) (MIT) | 0.13.0; `brush-core` 0.5.0 | the same, and `sh` |
| 3 | the same | 0.13.0; `brush-core` 0.6.0 | the same; the shell's `IFS`, `printf` and `export` defects fixed |
| 4 | the same | 0.13.0; `brush-core` 0.6.0 | generation 3 plus `expr nproc base64 od du install paste comm fold dd truncate printenv whoami kill sha256sum md5sum cksum` (`timeout` rejected; see [decisions.md](decisions.md)) |
| 5 | the same, plus [grep](https://github.com/uutils/grep) (MIT), [sed](https://github.com/uutils/sed) (MIT), and [findutils](https://github.com/uutils/findutils) (MIT) | 0.13.0; `brush-core` 0.6.0; `uu_grep` 0.2.0; `sed` 0.3.0; `findutils` 0.11.0 | generation 4 plus `grep`, `sed`, `find`, `xargs` |

The runtime has no `timeout`, `awk`, `diff`, `tar` or `gzip`: those come from
the environment or not at all (`diffutils` `0.6.0` was evaluated and omitted;
see [decisions.md](decisions.md)). uutils is not
GNU coreutils/grep/sed/findutils; where an option behaves differently, a
project that wants GNU declares those packages in its environment and gets them
ahead of the runtime on `PATH`. Published differences measured on macOS arm64
against GNU coreutils 9.12 (`add-runtime-coreutils-extension` D4):

- **`od -c` on bytes `0240..0377`:** under a UTF-8 locale, GNU uses locale
  `isprint()`, while uutils prints C-style octal escapes regardless of locale
  (identical to GNU under `LC_ALL=C`).
- **`printenv` under an empty `env -i` environment on macOS:** `devcroft` links
  Apple CoreFoundation/Security frameworks, so dyld initialization injects
  `__CF_USER_TEXT_ENCODING` when absent. `printenv NAME` and in-sandbox runs
  are unaffected.
- **`timeout` is omitted in generation 4:** `timeout` calls `setpgid`, so under
  a waiting shell (`sh -c 'timeout ...'`) cancelling a session left `timeout`
  and its descendants alive past cleanup on macOS arm64. Declare `coreutils`
  when `timeout` is needed, keeping in mind that GNU `timeout` behaves the same
  way under session cancellation (`docs/decisions.md`).

A generation identifies the runtime's behaviour (its utilities, their
upstream version and the absolute-path rules), not the devcroft release, and
changes only when one of those does.

### Pinned runtime objects

At `up`, devcroft materializes the embedded runtime binary (and on macOS,
`libdevcroft-redirect.dylib`) into an immutable, read-only content-addressed
object under `~/.local/share/devcroft-artifacts/runtime/<id>/` (`complete.sha256`),
keyed by runtime generation, target triple, and binary digest. `<project>/.devcroft/<name>/runtime/*`
symlinks, Linux namespace views, and `policy --render` (`runtime:gen-<N>`)
point at that immutable object rather than the mutable `devcroft` path on
`PATH`, so upgrading the outer `devcroft` binary does not mutate a running or
stopped sandbox until `--recreate`. Two sandboxes from the same binary share one
object under a shared store lease, and `rm` sweeps unreferenced runtime objects
after deleting the last consumer's `meta.json`.

## Provenance

`up` records one of these for every name and lookup form:

| Provenance | Meaning |
|---|---|
| `closure:<path>` | inside the provider's closure (the Nix store), pinned by its lock |
| `provider:<name>:<path>` | inside an artifact provider's own install (mise, pixi) |
| `runtime:gen-<N>:<path>` | devcroft's runtime, at the generation the sandbox started with; `path` is the link whose name selects the utility |
| `native:<provider>:<path>` | a host file in a sandbox whose provider declares native mode, on purpose and with a stated reason; no provider in a standard build does |
| `host:<path>` | a host file — not reproducible at this level |
| `absent (not present)` | nothing by that name on `PATH`, or no file at that path |
| `absent (refused by policy)` | the file exists on the host and the policy does not grant it (macOS) |
| `absent (not in the view)` | the file exists on the host and the sandbox's view does not contain it (Linux) |

It is computed from what the sandbox is actually given — its `PATH`, its
resolved grants, and on Linux the entries its view writes — without spawning
anything, and a test runs every name in both forms inside a real sandbox to
check that the record matches.

## The shell

A sandbox's shell is, in order: one on the environment's `PATH`, inside a
grant; one from the closure's requisites; the runtime's `sh`. The host's is
never granted. The runtime's is reached only where an environment has none,
which today is a mise or pixi project that installs none: `up` and `status`
say so there.

The runtime's shell is `brush_core` in a process of its own, always in POSIX
mode. It evaluates nothing before the command: no profile, no rc file, not
`ENV` or `BASH_ENV`, no brush configuration. It is not a complete POSIX shell;
[known-gaps.md](known-gaps.md) lists what it does not do, and the remedy is a
shell in the environment (pixi: `pixi add bash`). It never serves `bash`.

Qualification, `brush-core` 0.5.0, 2026-11-24, `spikes/brush-runtime/qualify.py`
against dash, the same on macOS arm64 and Linux aarch64. Generation 3
(`brush-core` 0.6.0) was remeasured on macOS arm64 on 2026-12-03 for the
behaviours below; they are unchanged:

| Behaviour | Qualified |
|---|---|
| POSIX mode as `sh`; `-c`, `-s`, `-e`, scripts, positional arguments, exit status | yes |
| `trap '' INT` | yes |
| a `trap` handler on a real `TERM`; `trap '' TERM`, `trap '' HUP` | no |
| `$!`; `wait PID`; `kill` with no signal, `kill -0` | no |
| startup, median, release | Linux 0.86 ms (a closure's bash 0.76, dash 0.17); macOS 5.5 ms (6.0, 1.8) |

## Temporary files and devenv

On macOS, standard sandboxes have a short, private temp directory available
through `TMPDIR`, `TMP` and `TEMP`. A writable directory supplied by the
project can override these variables. The redirect library also maps literal
`/tmp` and `/private/tmp` paths that the sandbox has no separate grant for.
A process without the library can still use `TMPDIR`. `down` empties the
private temp directory, and `rm` removes it along with the sandbox's home.

On macOS devenv publishes its per-sandbox directories in `DEVENV_DOTFILE`
and `DEVENV_RUNTIME`. devenv's default state directory is under the sandbox's
`HOME` and persists across restarts. Existing data stays in the checkout's
`.devenv/state`. Scripts that use the checkout's `.devenv/run` should switch
to `$DEVENV_DOTFILE/run` or `$DEVENV_RUNTIME`.

## Native mode

No provider in a standard build runs on the host's shell and userland. The
native swift provider did, on purpose: its toolchain runs the host's
`/bin/sh` (`xcrun` runs `sh -c` and reads `/var/select/sh`) and its signing
tools live in `/usr/bin`. It now compiles only behind the non-default
`research-swift-provider` feature, and a standard build refuses
`provider = "swift"` at layer `config`. In such a research build, `up`,
`status` and `policy --render` state the reason, and its host files are
recorded `native:swift` rather than warned about one by one.

A manifest cannot grant host `bin` files or directories (`[filesystem]` was
removed, and host tool grants were refused at layer `config` even before
removal). To pin your own utility such as `grep`, add it to the project's
environment.

## Where to see it

- `devcroft policy --render` lists every name and lookup form, then totals.
- `devcroft status` shows the totals and names every `host:` entry.
- `up` prints one warning when any name resolves to the host. It does not
  refuse to start.

## What a sandbox gets today

Measured 2026-11-22 on macOS arm64, by name, in real sandboxes:

| Provider | Shell | Userland by name |
|---|---|---|
| nix | bash from stdenv | GNU coreutils, grep, sed, gawk, findutils, diffutils, tar, gzip |
| devbox | bash from stdenv | the same, with or without a toolchain |
| flox | a bash from the closure's requisites | none |
| devenv | bash (bash-interactive) from its environment | GNU coreutils, grep, sed, gawk, findutils, measured 2026-11-28 on a project declaring only `ripgrep` and `jq` |
| mise, pixi | the environment's own `sh` if any, else the runtime's | only what the environment installs |

Since generation 1, every name the environment does not supply and the
runtime carries resolves to the runtime by name (`runtime:gen-N`), after the
environment's own executables and the shell's directory. The table above is
what the environment supplies before that.

On Linux (measured 2026-11-22, aarch64) the same holds by name for nix,
devbox and flox, and devenv supplies the full GNU userland as nix does, even
for a project that declares only two unrelated packages. `hostname` is absent
everywhere: coreutils does not ship it. No sandbox resolves a base name to the host.

By absolute path, a base name runs what it resolves to by name. On Linux the
view, a fleet agent's included, holds a link for each at `/bin` and
`/usr/bin`, and nothing else there but what a grant puts there. On macOS,
outside native mode, an exec of such a path is redirected. The exceptions on
both are in [known-gaps.md](known-gaps.md).

A process inside cannot modify what this rests on: `.devcroft/<name>/` is
read-only to it, except `home` (its `HOME`) and `run` (the service
supervisor's socket and log, an agent's report). Read-only mounts on Linux, a
write denial on macOS, listed as `filesystem.write_deny` by `policy --render`.
On Linux a process can still move `.devcroft` itself aside, since it sits in
the project: that takes the runtime off its own `PATH`, and the absolute paths
keep their targets. macOS refuses the move.
