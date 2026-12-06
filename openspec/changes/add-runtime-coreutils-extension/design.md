## Context

`add-own-userland` linked 39 uutils coreutils applets into `devcroft`
(generation 1). `embed-brush-runtime` added `sh` (generation 2) and moved it to
`brush-core` 0.6.0 (generation 3, `c0de3b1`), which is `GENERATION` on `dev`
today. `BASE_NAMES_REVISION` is 1. A sandbox's
`PATH` is the environment's, then the shell's directory, then the runtime.
Where an environment supplies a name, the runtime copy is never reached by
name or by absolute path (rule B).

The runtime is reached only where the environment is silent. Measured in
`docs/base-runtime.md`: nix, devbox and devenv supply GNU coreutils. flox,
mise and pixi supply only what is declared.

D6 of `add-own-userland` grows the inventory by decision against an option
corpus. The hooks half of that corpus is done and calls only floor names. The
agents half needs one logged run per agent (`DEVCROFT_LOG_EXECS`,
`scripts/exec-corpus.py`, `docs/agents.md`) and is still open. **No evidence
in the repository shows any of the 18 names below being called.** Their
selection is a judgment: these names often appear in build scripts,
Makefiles and CI-style shell. That judgment is the owner's to accept or
reject, per name.

`add-own-userland`'s requirement "The utility inventory is qualified and
published" asks for qualification against the options the qualified workloads
use. No workload has recorded use of these names, so that requirement can't be
met as written. Task 0.4 amends it (D4).

Verified on crates.io (2026-12-03): every `uu_<name>` below is published at
0.13.0, the floor's pinned version.

## Goals / Non-Goals

**Goals:**
- A flox, mise or pixi project gets the admitted names among these 18
  coreutils without declaring `coreutils`.
- No new component class. The applets use the same upstream, version, wrapper
  and dispatch as the floor.

**Non-Goals:**
- `grep`, `sed`, `find`, `xargs`, `diff`. These are still qualified under
  `add-own-userland` 5.2 against the corpus.
- `awk`, `tar`, `gzip`. There is no uutils crate for them, and they stay out of
  scope.
- Fixing brush's `kill` builtin (see D3).
- Any change to rule B, the `PATH` order or native mode.

## Decisions

### D1. Same upstream, same pin
Each applet is `uu_<name> = "=0.13.0"`, one row in the `applets!` macro and one
`uucore::bin!` entry. When uutils moves, the floor and the extension move
together, as one generation.

- Alternative: pin the extension separately. Rejected, because a generation
  describes one runtime, and two uutils versions would mean two `uucore`
  versions.

### D2. Base names grow with the inventory
The test `the_inventory_is_the_coreutils_floor_of_the_base_names` requires
that the inventory equal the runtime-supplied subset of `BASE_NAMES`, in
order. So every added applet is also a base name, and `BASE_NAMES_REVISION`
moves to the next revision (D5). The namespace, redirect, provenance and manifest-refusal code
iterates `BASE_NAMES`, so the new names get absolute-path links, macOS
redirection and the host-grant refusal without new logic.

- Alternative: runtime-only names that are not base names. Rejected. It
  breaks rule B: `/usr/bin/timeout` would reach the host on macOS, or be
  absent on Linux, while `timeout` by name runs the runtime.

### D3. `kill` is admitted for programs, not for the shell
In a sandbox whose `/bin/sh` is brush, `kill` typed in a shell is brush's
builtin, and builtins win. This applet does not fix the brush defects
published in `known-gaps.md` (`kill` with no signal, `kill -0`). It serves
programs that `exec` `kill` (`xargs kill`, Makefiles, `/bin/kill`, `env kill`).
The published gap stays as it is.

### D4. Qualification without the corpus
Each name is qualified against a short option list written in this change,
on macOS arm64 and Linux aarch64. The corpus replaces the list for any name
it covers. The list is a starting point, not a claim about usage:

| Name | Options |
|---|---|
| `timeout` | `N cmd`, `-s SIG`, `-k N`, `--preserve-status`, exit 124, child process group signalled |
| `expr` | arithmetic, `:` match, `length`, `substr` |
| `nproc` | bare, `--all` |
| `base64` | encode, `-d`, `-w 0` |
| `od` | `-An -tx1`, `-c` |
| `du` | `-sh`, `-s -k` |
| `install` | `-m MODE`, `-d`, `-D` (no `-o`/`-g`: the sandbox user is not root) |
| `paste` / `comm` / `fold` | `-d`, `-s`; `-12`, `-23`; `-w N` |
| `dd` | `if= of= bs= count=`, `status=none` |
| `truncate` | `-s N` |
| `printenv` / `whoami` | bare, one name; bare |
| `kill` | `-TERM PID`, `-0 PID`, `-l` |
| `sha256sum` / `md5sum` / `cksum` | file, `-c` check file; bare |

This list stands in for the corpus that `add-own-userland`'s inventory
requirement names. Task 0.4 amends that requirement: a name admitted by a
recorded judgment is qualified against the option list its admitting change
records, until the corpus covers the name.

Three names also depend on the sandbox, not only on uutils, so they are
qualified inside one as well as on the host. `whoami` resolves the user the
same way `id` does, which the floor already ships. `nproc` reads the CPUs the
process may use, which a fleet agent's limits can change. `timeout` puts
itself in its own process group, as GNU `timeout` does, so a session's cleanup
has to reach it.

GNU coreutils from a nix closure is the oracle. A difference is fixed by
excluding the name or by publishing the difference with its remedy (declare
`coreutils`). The behaviour is never silently patched.

`timeout` gets the most care: it creates a process group and forwards
signals, and on macOS it runs under Seatbelt. Its test checks that the child
is killed and that the exit status is 124.

Cancelling a session is a separate question, and it decides admission. The
keeper signals the session's process group (`kill(-pgid, …)` in
`src/keeper/connection.rs`, `SIGTERM`, then `SIGKILL` after the grace
period). When `timeout` is the session's command, it already leads that group,
so its own `setpgid` changes nothing. Under a shell that stays running and
waits for it, `timeout` moves itself and its child into a new group that the
keeper's signal doesn't reach. The outer shell dies, and `timeout` and its
descendants can outlive the session. So qualification runs both topologies on
both OSes and checks that the wrapper, its child and the child's descendants
are all gone. The result is an admission condition, not a published
difference. If a process survives, `timeout` is rejected, unless a keeper
change that makes cleanup reach a session's other process groups lands
first. This change doesn't make that keeper change.

Admission is per name, so nothing here assumes all 18. The inventory count,
the dispatch tests, the provider-row witness and the scenarios are derived
from the admitted list. The `HostToolGrant` case for an added name exists only
while `[filesystem]` exists and the name has been admitted. Once
`remove-manifest-filesystem` lands, a manifest can't grant any host path,
and that change tests its own refusal.

### D5. Generation numbering
Generation 3 is taken: it is `brush-core` 0.6.0, and projects can pin it. This
change and `add-runtime-git-history` both bump the generation and the base
names revision. Whichever lands first takes generation 4 and revision 2. The
other rebases onto it and takes generation 5 and revision 3. Neither reuses a
number.

## Risks / Trade-offs

- [The names are a judgment, not measured usage] → Admission is per name, by
  the owner. The decision record says "judgment" until the corpus confirms or
  replaces it.
- [uutils differs from GNU on an option a project uses] → D4's oracle
  comparison, published differences, and the documented remedy: declare
  `coreutils` and get GNU (rule B).
- [Binary size grows] → Measure the stripped size before and after on both
  hosts and record it in this design before the decision. No budget is set
  here.
- [Manifests that grant host `bin` paths of these names stop working] → This
  is intended (`add-own-userland`'s native-only rule). The error names the
  remedy. No repository manifest does this: checked with a grep over
  `samples/` and `tests/` as task 0.2. Once `remove-manifest-filesystem`
  lands, no manifest can grant a host path at all, and this risk is gone.

## Migration Plan

An unpinned project gets the new generation (D5) at its next
`up --recreate`. A project pinned to `generation = 3` is refused by the new
binary, which names both generations (existing behaviour). It updates the pin.
Rollback means installing the previous binary, which refuses a project pinned
to the new generation.

## Open Questions

- Should `cksum` stay, given it is rarely called directly? It is cheap. Keep
  it unless the owner rejects it.
- Should `sha1sum`, `sha512sum` or `b2sum` come too? Not proposed without
  evidence.
