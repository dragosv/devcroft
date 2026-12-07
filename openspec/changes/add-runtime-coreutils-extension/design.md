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
  hosts and record it in this design before the decision. On macOS arm64
  (Seatbelt build, `--release --bin devcroft`), baseline was `42,696,816` B
  unstripped / `35,147,984` B stripped (~33.52 MiB); with all 18 crates linked,
  size is `44,488,016` B unstripped / `36,646,936` B stripped (`+1,791,200` B
  unstripped, `+1,498,952` B / `+1.43 MiB` stripped). Linux aarch64 remains
  unmeasured on this host.
- [Manifests that grant host `bin` paths of these names stop working] → This
  is intended (`add-own-userland`'s native-only rule). The error names the
  remedy. No repository manifest does this: checked with a grep over
  `samples/` and `tests/` as task 0.2. Once `remove-manifest-filesystem`
  lands, no manifest can grant a host path at all, and this risk is gone.

## Phase 1 Qualification Measurements (macOS arm64)

Measured on macOS arm64 (`Seatbelt` backend) against GNU coreutils `9.12`
(`/nix/store/85xccc0wq2nqmp5ivaqbbb36mr5pkxxf-coreutils-9.12/bin`) and `9.11`
(`nix-probe-sample`). Linux aarch64 measurements remain pending.

### Preconditions and build delta (0.1–0.4, 1.1–1.4, 2.5)
- **Baseline release binary:** `42,696,816` B unstripped, `35,147,984` B
  stripped; `THIRD-PARTY-LICENSES.md` had `566` dependencies (`128` distinct
  texts, `24` Apache-2.0 substituted).
- **18-crate release binary:** `44,488,016` B unstripped (`+1,791,200` B),
  `36,646,936` B stripped (`+1,498,952` B / `+1.43 MiB`).
- **Dependency and licence delta:** `Cargo.lock` gained `35` packages
  (`THIRD-PARTY-LICENSES.md`: `600` dependencies, `+34` shipped entries, `131`
  distinct texts). Only `uucore 0.12.0` (`brush-builtins`) and `uucore 0.13.0`
  exist. Added licences are all permissive (`MIT`, `Apache-2.0`, `CC0-1.0`,
  `MIT-0`, `BSD-2-Clause`); `blake2b_simd 1.0.5` (`MIT`, upstream tarball omits
  workspace-root `LICENSE`) has its upstream `LICENSE` vendored at
  `scripts/license-texts/blake2b_simd.txt`.
- **0.2 / 0.3 / 2.5:** `samples/`, `tests/`, `docs/` have 0 `[filesystem]`
  `HostToolGrant` entries (`remove-manifest-filesystem` already landed at
  `85a6a74`, so 2.5 is skipped). `add-own-userland` 5.1 (corpus) is still open,
  and 0.4 amended `add-own-userland`'s inventory spec (`openspec validate
  add-own-userland --type change --strict` passes).

### Task 2.2 D4 oracle results (macOS arm64 vs GNU coreutils 9.12)
47 total checks across all 18 candidates (`target/release/devcroft` symlinks):

| Name | Options checked | macOS arm64 result | Notes |
|---|---|---|---|
| `timeout` | `N cmd` (timeout & ok), `--preserve-status`, child PG | PASS (exact) | Same exit 124 / 0 / 143 and PG signalling |
| `timeout` | `-s KILL`, `-k N` | DIFF (waitpid) / PASS (shell) | Both produce `$? == 137` in `/bin/sh`; direct `waitpid` sees signal `-9` for GNU (re-raises `SIGKILL`) vs exit `137` for uutils |
| `expr` | `+ * / >`, `: match`, `length`, `substr` | PASS (exact) | |
| `nproc` | bare, `--all` | PASS (exact) | |
| `base64` | encode, `-d`, `-w 0` | PASS (exact) | |
| `od` | `-An -tx1` | PASS (exact) | |
| `od` | `-c` | DIFF (UTF-8) / PASS (`LC_ALL=C`) | Identical under `LC_ALL=C`; in UTF-8 locale GNU uses locale `isprint()` on `0240..0377` while uutils prints octal escapes |
| `du` | `-sh`, `-s -k` | PASS (exact) | |
| `install` | `-m MODE`, `-d`, `-D` | PASS (exact) | Mode, dirs, and bytes match |
| `paste` | `-d`, `-s` | PASS (exact) | |
| `comm` | `-12`, `-23` | PASS (exact) | |
| `fold` | `-w N` | PASS (exact) | |
| `dd` | `if= of= bs= count=`, `status=none` | PASS | Bytes, exit code, `status=none` empty stderr match; default rate line differs trivially by elapsed timing |
| `truncate` | `-s N`, `-s +N` | PASS (exact) | |
| `printenv` | `NAME` (present & missing) | PASS (exact) | |
| `printenv` | bare (`env -i A=one B=two`) | DIFF (host dyld) | macOS CoreFoundation/Security framework init inside `devcroft` adds `__CF_USER_TEXT_ENCODING=0x1F5:0x0:0x2` when unset |
| `whoami` | bare | PASS (exact) | |
| `kill` | `-TERM PID`, `-0 PID`, `-l`, `-l 15`, `-l TERM` | PASS (exact) | |
| `sha256sum` | file, `-c` (pass & fail) | PASS (exact) | |
| `md5sum` | file, `-c` (pass & fail) | PASS (exact) | |
| `cksum` | bare | PASS (exact) | |

### Task 2.3 `timeout` in a real Seatbelt sandbox (`pixi` `runtime:gen-4`)
- In-sandbox basic checks passed: `timeout 1 sleep 5` -> `124`,
  `timeout -s KILL 1 sleep 5` -> `137`, `timeout --preserve-status 1 sleep 5` -> `143`.
- **Topology 1 (`timeout` is the session command:** `devcroft exec -- timeout 60 sh -c 'sleep ... & sleep ... & wait'`):
  - `SIGINT` (`client_rc=130`): `0` survivors after cleanup + 4.5s (`timeout`, `sh`, both `sleep` gone).
  - `SIGKILL` to `devcroft exec` (keeper grace escalation, `client_rc=-9`): `0` survivors after +4.5s.
- **Topology 2 (`timeout` under a waiting shell:** `devcroft exec -- sh -c 'timeout 60 sh -c "sleep ... & sleep ... & wait"; echo done'`):
  - `SIGINT` to `devcroft exec`: outer `sh` (PGID `40034`) died (`timeout`'s PPID became `1`), while `timeout` (`PGID=40035`), inner `sh`, and both `sleep` grandchildren **all 4 survived** past +4.5s (and `devcroft exec` timed out at 8s waiting on open session pipes).
  - `SIGKILL` to `devcroft exec` (keeper `SIGTERM` -> 2s grace -> `SIGKILL` to `-40256`): **all 4 survived** (`timeout` PGID `40257`, PPID `1`, inner `sh`, and both `sleep` grandchildren) past +4.5s.
  - **GNU `timeout` 9.11 comparison (`nix` sandbox, Topology 2, `SIGINT`):** identical survival (`4` survivors in `timeout`'s own PGID `38588`, PPID `1`).
  - **Admission verdict under D4:** **`timeout` fails task 2.3's admission condition** on macOS arm64 because descendants outlive session cancellation in Topology 2. Reject `timeout` in task 3.1 unless a keeper process-group/tracking cleanup change lands first.

### Task 2.4 Provider-row witness (macOS arm64 Seatbelt)
- `mise` (`samples/mise-sample`) could not provision on macOS arm64 (`mise.lock` only pins `linux-arm64`), so `pixi` (`samples/pixi-sample`, `osx-arm64`, no `coreutils` declared) was used for the artifact-tier witness.
- **`pixi` (`runtime:gen-4`):** `devcroft policy --render` shows all 18 extension names resolving to `runtime:gen-4:<sandbox>/.devcroft/qualify-pixi-ext/runtime/<name>` in both bare-name and `/bin`/`/usr/bin` forms. Inside Seatbelt: `whoami` -> `devcroft`, `nproc` -> `12`, `nproc --all` -> `12`, `sha256sum devcroft.toml` -> matches exact digest.
- **`nix` (`samples/nix-probe-sample`):** `devcroft policy --render` shows all 18 names resolving to `closure:/nix/store/0y55d4qc8fmdhmn3c890m0zbaksprycj-coreutils-9.11/bin/coreutils` in both lookup forms. Inside Seatbelt: `whoami` -> `devcroft`, `nproc` -> `12`, `nproc --all` -> `12` (matches `pixi`). Linux fleet `--host-root` and `--fleet-cpus` remain pending on Linux.

### Task 3.1 Owner decision and final 17-crate delta (macOS arm64)
- **Decision (2026-12-07):** Admit the **17** candidates that passed D4 (`expr`,
  `nproc`, `base64`, `od`, `du`, `install`, `paste`, `comm`, `fold`, `dd`,
  `truncate`, `printenv`, `whoami`, `kill`, `sha256sum`, `md5sum`, `cksum`),
  setting `GENERATION = 4`, `BASE_NAMES_REVISION = 2`, and `INVENTORY.len() = 56`
  (`39` floor + `17` extension). Reject **`timeout`** per Task 2.3's Topology 2
  survival failure (recorded in `docs/decisions.md`).
- **Final 17-crate release binary (`--release --bin devcroft`, macOS arm64):**
  `44,440,464` B unstripped (`+1,743,648` B vs baseline), `36,612,744` B
  stripped (**+1,464,760 B / +1.40 MiB** vs baseline).
- **Final dependency count (`THIRD-PARTY-LICENSES.md`):** `599` dependencies
  (`+33` vs `566` baseline), `131` distinct texts, `25` Apache-2.0 substituted.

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
