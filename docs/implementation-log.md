# Implementation log

What was built, in the order it was built, and — more usefully — **what
turned out to be wrong along the way**. Moved here from the README, which
had accumulated 376 lines of this and had stopped being readable as an
introduction to the project.

Kept rather than deleted, deliberately. Most of these entries record a
belief this project held, tested, and had to correct: a `--json` flag that
looked like a fix and wasn't, a tier that could not be stacked with
Landlock, a capability claim refuted by one command. The corrections are
the durable part — they are why several decisions look the way they do,
and re-deriving them would cost more than keeping them.

**This is history, not current state.** For what devcroft does today see
the README; for why a given thing was rejected see
[decisions.md](decisions.md); for what is in flight see `openspec list`.
An entry here describes what was true when it was written.

---

**MVP implementation underway — 23/25 tasks.** A `..` path-traversal gap in
task 2.1's `filesystem.allow`/`read`/`deny` validation, and a task 3.2
reproducibility gap where flox activation inherited whoever's shell ran
`up` (personal `PATH`, ad hoc env vars) instead of a fixed environment,
were both found and closed along the way — see the git history for each
fix. The fd-passing keeper trick
(spike binary, task group 1) is proven on both Linux/Landlock and
macOS/Seatbelt; the config/policy compiler, the environment provider layer
(`flox` resolution, task group 3), the keeper's spawn protocol (control
socket, session registry, pty allocation — task 4.1), the supervisor
(`up`/`down`/`rm`, idempotent with crash recovery and `--recreate` — task
4.2), read-only sandbox introspection (`status`/`logs`/`ps` — task 4.3), and
sessions — task group 5 in full: one-shot `exec` with exit-code
propagation, cwd mapping, and signal forwarding (5.1); interactive `shell`
with a real pty, resize propagation, and a `$SHELL`-then-`/bin/sh` fallback
(5.2); and auto-up (`exec`/`shell` bring a cold sandbox up themselves unless
`--no-up`, 5.3) — are implemented and tested end to end against real `nono`
and `flox`. Task group 6 (SSH endpoint) is now complete except for its
cross-editor validation matrix (6.5, nearly done — OpenSSH and rsync are
validated by real end-to-end tests, VS Code Remote-SSH and Cursor are
validated by real manual connections against a live sandbox, only Zed
remains (no CLI to drive it here) — see
[docs/ssh-validation.md](ssh-validation.md)): an SSH server (russh)
embedded in the
keeper on a second unix socket, mode 0600 in the state dir's mode 0700, bound
host-side and fd-passed the same way the control socket is, with publickey
auth against the devcroft client keypair and a fresh ephemeral host key per
`up` (6.1); `devcroft proxy <name>.devcroft` and `devcroft ssh-config
[--write]` (6.2); and full channel support (6.3/6.4) — exec, pty/shell with
resize and an env allowlist (`TERM`/`LANG`/`LC_*`), exit status, the `sftp`
subsystem (also what modern `scp` speaks by default), and `-L` direct-tcpip
forwarding gated by nothing devcroft-specific — it just lets the sandbox's
own network restriction accept or reject the target, same as every other
syscall the keeper makes. All of it is tested against the real `ssh`/`scp`/
`sftp` CLIs through a real `devcroft proxy` subprocess, not just a russh test
client. Task group 7 (CLI polish & release) is well underway: `devcroft
init` detects an existing flox environment or a bare single-ecosystem
toolchain pin (`rust-toolchain.toml`/`.nvmrc`/`.python-version`) and
generates a minimal manifest without ever overwriting one without
`--force`; its default sandbox name (the directory slug) is disambiguated
with a short path-derived suffix only on a real collision against another
project's already-existing state — e.g. two unrelated projects both named
`api` — so the common case keeps the plain slug and only a genuine clash
gets a suffix; `devcroft doctor` reports backend presence/version-range, kernel
sandboxing capability, the provider binary, `ssh-config` managed-section
state, and (when a manifest is discoverable) which of its aspects would be
degraded on this host, with every `FAIL` naming its fix (7.1). The rest of
the command surface is wired up too, each with the stable 0–5 exit codes
and layer-named errors the cli spec's error contract requires: `up`
(idempotent, `--recreate`), `down`, `rm`, `status`, `logs`, `ps`, `policy
--render`, `why --path`/`--host`, and `ssh` (execs a real system `ssh` with
the right options pre-filled). Destructive operations (`rm`, `up
--recreate`) refuse to run non-interactively without `--yes` (7.2). Two
sandboxes now have end-to-end coverage
running side by side with disjoint state and independently-enforced
policy, and a keeper survives a freeze/resume cycle (`SIGSTOP`/`SIGCONT`
on the keeper pid, the realistic proxy for host suspend/resume available
in this environment) with the next command transparently confirming
health rather than assuming it (7.3).

**Post-MVP:** `add-nix-provider` is implemented — nix flakes as a second
`env.provider` value alongside flox, same closure tier, same contract
(`Provider` trait, host-side activation capture, store grants, staleness
fingerprinting). `init` and `doctor` both learned about it; see
[samples/nix-flake-sample](../samples/nix-flake-sample/) for a working
example and `openspec/changes/archive/2026-11-08-add-nix-provider/` for the full spec. This
also closed a real, pre-existing gap that predated nix entirely: `policy
--render`/`why` never showed *any* provider's store grants before this
(`Origin::Provider` existed since MVP with no caller) — fixed for flox
and nix alike.

**Superseded — the hardened tier described in the next three paragraphs was
removed** (`remove-gvisor-backend`; see Limitations below for why, and the tag
`gvisor-backend-last` to recover the code). The history is kept rather than
deleted because the measurements in it are the durable part: what stacking
Landlock on a container runtime actually costs, and three integration defects
that only real toolchains surfaced.

**`add-hardened-tier`/`add-gvisor-backend` were implemented and
verified live**, end to end, against a real rootless `runsc` (17/17 and
28/28 tasks). The manifest's `[sandbox].isolation` key, the
`SessionBackend` trait `lifecycle::up` dispatches sessions through, and
the `gvisor` module (OCI bundle synthesis from the same `CompiledPolicy`
the process tier compiles, `runsc` command assembly, `doctor`
diagnostics, a pinned `runsc` install in the devcontainer) are all
implemented, unit tested, and covered by real-tooling integration tests
(`tests/gvisor_hardened_e2e.rs`, `tests/hardened_tier_ssh_parity.rs`,
`tests/hardened_services_wiring.rs`) that self-skip wherever `runsc`
isn't functionally usable, the same convention every other real-tooling
test in this suite already follows. One correction along the way, made
before any code shipped against the wrong assumption: an earlier draft
leaned on gVisor's per-sandbox netstack to close the listen-socket gap
below for free, but `runsc` rejects that mode outright under
`--rootless`, and devcroft runs unprivileged everywhere by design — so
the hardened tier shares the host's network namespace exactly like
`process` does, and does **not** close that gap either (see the note
below).

**Getting a real `runsc` running here took two fixes, landed in
sequence, each confirmed against the running container rather than
assumed:** first, `.devcontainer/devcontainer.json` sets
`"runArgs": ["--security-opt", "seccomp=unconfined"]` — the container
runtime's default seccomp profile was blocking `clone(CLONE_NEWUSER)`
for a process without effective `CAP_SYS_ADMIN` (not the more commonly
cited `kernel.unprivileged_userns_clone` sysctl, which doesn't exist on
this kernel at all), diagnosed directly against `/proc/self/status` and
confirmed fixed by a later rebuild: `unshare --user --map-root-user` and
`runsc --rootless --platform systrap do true` both now succeed in this
devcontainer. Second — and this is what actually let a full `up` at
`isolation = "hardened"` complete — the Landlock profile this module
used to apply to itself before exec'ing into `runsc run`, as defense in
depth additive to gVisor's own Sentry confinement, was **removed**. It
turned out to make `--rootless` bootstrap fail unconditionally on every
host, not just this one: `runsc run`'s own chroot setup issues a
`mount()` call to change mount propagation, and that call returns
`EPERM` under *any* active Landlock ruleset regardless of what it
grants — confirmed by elimination (a ruleset granting `/` full
read-write still failed identically), and Landlock cannot mediate
`mount()` in any current ABI, so no grant could have fixed it. This had
never been exercised against a real unprivileged user namespace before
today; see `src/gvisor/runner.rs`'s module doc and
`openspec/changes/archive/2026-11-08-add-flox-services/tasks.md` task 6.5 for the full
evidence trail.

With both fixes in, and two more real bugs caught by the same live run
and fixed alongside them — `oci_spec::build`'s bundle never pre-created
each mount's destination directory inside `rootfs/` (gVisor's gofer
requires one to exist before it will bind onto it), and `root.path` was
a relative `"rootfs"` where gVisor's own symlink-escape guard requires
an absolute path — **a full `up` at `isolation = "hardened"` now
completes end to end**: `exec` and the SSH round trip both work (a third
bug, `runsc_command::exec_args` inserting a `--` separator `runsc exec`
doesn't expect or want, was found and fixed by this same run), and a
project declaring `[services]` gets a real `process-compose` running
inside the sandbox via `runsc exec`, with `ps`/`status`/`logs` showing
it and `down` reaping it cleanly. Every one of this tier's claims that
was previously "implemented but unverified" is now verified live, not
just reasoned about.

**`own-policy-baseline` is implemented.** Every profile devcroft compiled
used to carry 240 rules across 18 backend policy groups that `policy
--render` could not show — a typical sandbox rendered 8 rules and shipped
248. The unrendered majority came from nono injecting its full group set
into any profile, `extends: "default"` or not (confirmed with `nono
profile diff`: `extends` contributes exactly one setting, `signal_mode`).
Fixed at the root: the compiled profile now names, via `groups.exclude`,
every group it declines — `system_read_linux_core`/`system_read_macos`
(broad host `/usr/bin`, `/lib`, `/usr/share` access that contradicted
devcroft's own closure-tier thesis) and the inert `dangerous_commands*`
blocklist (verified live that `rm`/`cp` both succeed under it — `wrap`
has no resident supervisor to enforce a command blocklist, so emitting it
would claim a protection that isn't real). `signal_mode` is now set
explicitly rather than inherited. What still reaches the backend outside
devcroft's own rules — the eight required deny groups plus five narrow
optional ones (`/tmp`, `/dev` writes, a handful of `~/.local`/Homebrew
paths) this change deliberately leaves alone — is rendered too, sourced
live from `nono profile groups <name> --json` and attributed to
`backend:<group>` rather than devcroft's own `baseline`, so `policy
--render` now accounts for literally everything reaching the backend, a
claim verified by a test that resolves a real compiled profile through
nono and asserts nothing comes back unaccounted for.

The result is real, not cosmetic: `/usr/bin/gcc` and `/bin/ls` are now
denied inside every process-tier sandbox, verified live against
`samples/flox-clap-sample` (a full `cargo build` still succeeds, entirely
from the flox closure) and `samples/nix-go-sample` (`go build` too, once
`/tmp` — needed for Go's build scratch dir — was added to the sample's
own manifest, the same declaration any project needs now that the
baseline no longer grants it implicitly). Two independent, pre-existing
bugs were found and fixed along the way, both host-toolchain-passthrough
masking the same class of gap this change targets: `devcroft shell`'s and
the SSH server's `$SHELL`-then-fallback logic used to fall back to an
absolute `/bin/sh`, a host path no provider closure can ever satisfy —
now a bare `sh`, resolved by `PATH` inside the sandbox like every other
command, so a project that installs a shell into its closure gets a
working `devcroft shell`. And a generated `process-compose` services
config relied on its own undeclared `/usr/bin/bash` default, fixed by
naming `sh` explicitly (`shell_command` in the generated config) for the
same reason. `doctor`'s backend check now also exercises the actual
interface — schema validation and a live check that `groups.exclude`
still resolves the way the compiled policy assumes — rather than asserting
a version number alone, and the tested range widened to `>=0.71.0,
<0.75.0`, verified against both ends live.

**`use-nono-library` is implemented.** The process tier no longer execs a
`nono` binary at all — `nono` moved from a runtime `PATH` dependency to a
linked library, and the keeper applies the compiled policy to *itself*
directly (`nono::Sandbox::apply_auto`) right after inheriting its
listener fds, closing the fd-passing hop through a foreign process the
architecture's own listener-before-restriction invariant always described
as temporary. `nono` is no longer required on `PATH` for `up`/`exec`/
`down` to work; `doctor`'s backend check now reports kernel/platform
support (`Sandbox::support_info()`) instead of a binary version. Verified
live: a full `cargo build` under `flox-clap-sample`, with the built
binary running, `/usr/bin/gcc` and `~/.ssh` denied throughout, and no
`nono` process anywhere in the sandbox's process tree.

This is a real, security-relevant scope narrowing, not a side effect:
own-policy-baseline's rendering of nono-cli's ~100-path group catalog
(browser cookies, keychains, shell history, dotfiles beyond devcroft's
own baseline) is gone along with it — that catalog is a pure `nono-cli`
concept, invisible to the raw library. The process tier's credential/
privacy protection is devcroft's own `SENSITIVE_PATHS` (`~/.ssh`,
`~/.aws`, `~/.config/gcloud`, `~/.kube`) and `DEVCROFT_DATA_DIR`, exactly
as before, and always the load-bearing part — nono-cli's broader catalog
targets a different threat model (wrapping an arbitrary, possibly
untrusted AI agent with broad host access) than devcroft's (a project's
own code, running against a curated provider closure). Confirmed with the
project owner rather than assumed; see `openspec/changes/use-nono-library/design.md`
Decision 5 for the full reasoning.

`network.allow` (domain-level filtering) was unaffected by *this* change
in the sense that mattered at the time: it was already non-functional
under devcroft's `nono wrap`-based invocation (`wrap` has no resident
supervisor, and domain filtering needs one — verified live that a `curl`
to an *allowed* domain got the identical kernel-level denial as an
unrelated one), and still compiled to a plain network block under the
library. **Superseded by `add-egress-proxy`, which fixed it for real**:
`network.allow` now compiles to `NetworkMode::ProxyOnly` (a Landlock
`NetPort`/Seatbelt rule permitting `connect()` to a resident proxy's port
and nothing else), and that proxy makes the actual per-hostname decision.
Verified live end to end (`tests/egress_proxy_e2e.rs`): a real `up`, a
real `curl` inside the sandbox, an allowed loopback host reachable
through the proxy, a nearby-but-not-allowlisted one refused with a `502`
naming it.

**Service reporting was rebuilt after a review found it silent in four
different ways.** All four shared one shape: a service problem that
showed up as *nothing at all*. `status` learned service state only by
asking `process-compose`, so anything the supervisor could not answer for
vanished rather than being reported — against the `services` spec's own
"SHALL NOT be omitted from service listings".

- **A dead supervisor looked like a healthy sandbox.** Three declared
  services plus a `process-compose` that died at startup produced output
  byte-identical to a project declaring no services; the only trace was a
  line in the keeper log. `up` now records the declared service names,
  and `status`/`ps` reconcile the live answer against them, so an
  unreachable supervisor is named and its services still listed.
- **Two of the four service states were wrong, measured live against
  process-compose 1.120.0 rather than assumed.** A service still waiting
  on a `depends_on` gate reports `is_running: false, exit_code: 0` — read
  by exit code alone, `status` called it "exited", so a service that
  hadn't started yet looked like one that had already finished. A service
  *skipped* because its dependency failed reports `exit_code: 1` that no
  process ever produced, rendering as "failed (exit 1)", an invented
  failure. Both now report as themselves. `exit_code` remains
  authoritative for services that actually ran, because a real crash
  reports `status: "Completed"` exactly like a clean exit does.
- **Service artifacts were keyed on the project root alone.** Two
  sandboxes with different names sharing one root overwrote each other's
  generated config, raced for one supervisor socket, and each reported
  the other's services. They now live in `.devcroft/<sandbox-name>/`, and
  `rm` cleans up the directory it created. Since the path grew a level,
  `up` also checks it against the OS socket-path limit and fails at layer
  `config` rather than letting the supervisor fail to bind for an
  unstated reason.
- **`.devcroft/` was gitignored nowhere**, so devcroft's own generated
  files left `git status` dirty in every worktree — worst in exactly the
  fan-out flow it targets. `init` now adds the entry.

One hardening fix came with them: `status`/`ps` read a socket the
*sandbox* controls, which is accident protection at the process tier and was
a real trust inversion at the since-removed hardened tier, where
`--host-uds=create` existed precisely to let the host reach inward. The
hardening stands on its own merits regardless. That read now verifies the path
is a socket owned by the invoking user, caps the response size, and
bounds the whole exchange rather than only each individual read.

**`add-flox-services` is implemented.** A flox environment's documented
`[services]` declarations are read host-side at `up`, started **inside**
the sandbox after restriction (they are project code, so they get no
provisioning privileges), supervised by the keeper for the sandbox's
lifetime, and reaped at `down`. `status`/`ps`/`logs` report them per
service; no new top-level command was added, and a test pins that closed
surface so `devcroft services` cannot quietly appear later.

devcroft generates its own process-compose config from the published
schema rather than shelling out to `flox services` (which would need the
flox binary executable inside the profile — what the "environment
resolves once" invariant already rejects) or consuming flox's
undocumented generated one. The stated cost: `flox services status` run
by hand shows nothing, because flox did not start these processes.
`devcroft doctor` says so explicitly in any project that declares
services, rather than leaving an empty list to be misread.

**Finishing it found a real defect in teardown, and the first fix for it
was wrong.** The `services` spec promises no service process survives
`down`, verified by observing process absence rather than by trusting a
stop command. It did not hold: the shutdown handler killed the registered
*process group*, which is process-compose's, while process-compose puts
each service in a group of its own — so a service that ignores SIGTERM
outlived `down`, got reparented to init, and kept running. Every earlier
services test used a process that dies politely, which hid it completely.

The first fix set process-compose's per-process `shutdown.timeout`, which
reads exactly like the missing escalation, and an initial probe seemed to
confirm it. The probe was an artifact — process-compose was a background
job of a shell that exited moments later, and that is what cleaned up the
group. Re-measured in isolation with `setsid` and ten seconds to act,
process-compose 1.116.0 does not escalate at all: it hangs after logging
"Caught terminated" with the stubborn child still alive. The working fix
keeps the guarantee where the spec puts it — devcroft's: the keeper asks
the supervisor for its service pids before signalling anything, and
includes each service's own process group in both sweeps. (The hardened tier
had a different mechanism — teardown destroyed the sandbox, taking everything
in it — which is moot now that the tier is gone.)

**`add-devbox-provider` is implemented.** devbox is a third closure-tier
`env.provider`, resolved by capturing `devbox shellenv --pure` (never
`devbox run`, which — measured, not assumed — runs a project's
`shell.init_hook`; `shellenv` never does, in any variant) and reusing the
same fixed-baseline diff, store-grant, and staleness machinery flox and
nix already share. This is the second provider proposed purely to
confirm the `Provider` trait generalizes to a substrate the first two
don't share (devbox has its own resolver and its own lockfile format, no
flake underneath), and it does: only `src/provider/mod.rs` (dispatch
arms) and `src/provider/validate.rs` (one name moved lists) changed
shape beyond the new module. See
[samples/devbox-citytime-sample](../samples/devbox-citytime-sample/) for a
working example.

Two corrections were found live while implementing, not while designing —
both narrowed what the change originally assumed devbox needed:

- **The lockfile precondition checks key presence, not per-system
  coverage.** A draft precondition required a declared package's
  `devbox.lock` entry to cover the system `up` runs on, reasoning that an
  entry resolved only for another platform leaves the current one
  unresolved. Measured against a real capture: it doesn't — devbox
  resolves any system from the entry's *pinned commit reference*, which
  is system-independent, without touching the lockfile. What actually
  contacts a package index and rewrites the lockfile — confirmed
  directly, `nixpkgs-unstable` fetched from `cache.nixos.org`, lockfile
  mutated on disk — is a declared package with **no key at all** in
  `devbox.lock`. The precondition checks exactly that.
- **Store grants need no profile-symlink resolution.** A devbox project's
  declared packages reach `PATH` through a `.devbox/nix/profile/default`
  symlink chain rather than as bare store paths, which looked like it
  would require deriving grants by resolving that chain instead of
  reusing the other two providers' scrape-`PATH`-for-`/nix/store`
  mechanism. It doesn't: that mechanism already returns only the coarse
  `/nix/store` root, never an enumerated path, and devbox's own stdenv
  wrapper puts real `/nix/store/...` entries on `PATH` regardless of
  declared packages — so the existing mechanism, reused completely
  unchanged, already grants everything the symlink resolves to. Verified
  with a package outside devbox's stdenv (ripgrep), so the claim is
  falsifiable rather than assumed.

Both are recorded in `openspec/changes/archive/2026-11-08-add-devbox-provider/design.md`
decisions 1a and 1b, corrected in place rather than left standing next to
their own contradiction.

**Then an adversarial review of the shipped result found the precondition
did not deliver the rule it was written for**, and that is worth stating
plainly because the change had already been committed as complete.
`up` rewrote the user's `devbox.lock` during provisioning — precisely
what the `env-provider` spec says resolution SHALL NOT do. A project
whose every *declared* package was locked still slipped through, because
`devbox.lock` also carries devbox's own base nixpkgs entry, which no
per-package check can see; `up` resolved that entry against the floating
`nixpkgs-unstable` branch and wrote it to disk. Now enforced by comparing
the lockfile's bytes across capture and restoring + failing on any
change — a byte comparison rather than a larger precondition, since the
base entry's key is not a constant (a project pinning `nixpkgs.commit`
locks under a different one) and predicting it would mean reimplementing
devbox's resolution rules.

That carried a second correction with it: **"declares no packages" does
not mean "nothing to resolve"**. A zero-package devbox project still gets
its stdenv from that same unpinned base, so it is reproducible only once
`devbox install` has written a lockfile. The spec scenario asserting such
a project needs none, `init`'s matching advice, and three tests were all
wrong in the same way, and are corrected together. Two of this change's
own tests had also been passing for the wrong reason, because `devbox
add` — unlike `devbox install` — does not write a complete lockfile.
---

**A published gap turned out to be a wrong diagnosis.** The README once
claimed there was no way to express "no outbound access, but I can still
run my dev server" — a `network` policy that blocked all connections was
assumed to also block `bind()`/`listen()`. False: nono's profile schema
has always carried an `open_port` field; devcroft simply never emitted it.
`[network].ports` now does — `default = "deny"` plus `ports = [3000]`
binds `127.0.0.1:3000` while egress stays filtered and ungranted ports
stay denied, verified end to end in `tests/network_ports_listen.rs`. Worth
recording how long the wrong claim survived unchecked: it was repeated
across the docs and treated as an architectural constraint, and one `nono
profile schema` invocation refuted it.

---

**Isolation and egress stopped being mutually exclusive, and a recorded
blocker turned out to be about the wrong thing.** `wants_network_isolation`
originally refused any sandbox with `network.allow`, on the reasoning that
an isolated namespace has no route to the host-bound egress proxy and
bridging one needs a forwarding helper (pasta/slirp4netns) blocked on
`/dev/net/tun` — which `add-linux-agent-fleet`'s D5 spike had measured as
absent here.

That reasoning was about **IP routing**, which devcroft never needed. It
needs TCP streams reaching a proxy. A *pathname* unix socket crosses a
network namespace, because it is a filesystem object governed by the mount
namespace rather than by netns. So the proxy gained a unix listener and the
keeper relays to it from inside the namespace, and a sandbox now gets its
own port table *and* filtered egress — the combination an agent actually
needs, and the one shape devcroft could not produce.

Worth keeping because the mistake is reusable: a blocker had been recorded
accurately (the TUN device really is absent) against a requirement that was
never the actual one.

**The same property is a hole in the boundary.** Landlock's network rules
cover TCP only, so AF_UNIX connect falls through to plain filesystem
permissions — a sandbox reaches any world-accessible unix socket, including
`/nix/var/nix/daemon-socket/socket` with `/nix` ungranted, which is the
package-manager authority `sandbox-provisioning` says agents must not hold.
`sandbox-provisioning`'s design.md had asserted the opposite. Recorded as a
gap that a test asserts *because it is open*
(`tests/unix_socket_not_mediated.rs`), so closing it fails loudly rather
than leaving another stale claim. The fix is a mount namespace, not seccomp
— measured — and is specified as `add-mount-isolation`.

**And the isolation work broke something no test could see.** Giving a
sandbox its own namespace also took its declared ports off the host's
loopback, so "run a dev server, open localhost:3000" stopped working for
exactly the `default = "deny"` shape the docs recommend. Every port test
devcroft had was written from *inside* the sandbox — binding via `exec`,
counting processes from the host — and all stayed green while the property
a user cares about disappeared. A test that only looks from inside the
boundary cannot see a change in what the boundary exposes.

**A correction that did not reach the artifacts people act on.** The D5/D9
findings above were written into fleet's `design.md` and left out of its
`tasks.md`, where a blocking gate ("no proxy work starts until this
resolves") stood unqualified for another commit. design.md is read to
understand; tasks.md is read to decide what to do next. Correcting only the
first is how a stale blocker survives being disproved.

**A release review, and the number it changed.** Auditing everything for a
first publish moved the version from `0.1.0` to `0.0.1`. Not a
downgrade of confidence in the code — the same code either way — but a
correction of what the number *claims*. `src/lib.rs` already told readers
the modules are internals with no stability guarantee, and `0.1.x` says
the opposite to cargo, which resolves `0.1.1` for a `0.1.0` dependant.
`0.0.z` is the one range treated as incompatible with itself, so the
assertion in the doc and the constraint in the resolver finally agree.
The second reason is the roadmap's own: the next milestone is titled "the
boundary is what the documentation says", which concedes today's is not,
and `tests/unix_socket_not_mediated.rs` asserts the hole. The more
confident number belongs on the more finished thing.

**The audit found one real blocker, of a kind the previous audit was
structured not to see.** `src/bin/` targets are auto-discovered, and the
`include` allowlist matched `spike.rs` — so `cargo install devcroft` would
have put a second binary, named `spike`, on every user's PATH. The earlier
packaging audit had been thorough about the package's *contents* (265
files and 2.0 MB cut to 50 and 781 KB) and asked nothing about what those
contents would *install*, which is a different question with a different
failure mode. Fixed by excluding the source, since removing the file
removes the target.

**And it retired a gap that had already been closed elsewhere.**
`docs/ssh-validation.md` still described "no outbound access, but my dev
server can still listen" as inexpressible, the finding that blocked VS
Code. `network.ports` has since emitted nono's `open_port` alongside
`block: true`, so that combination works and `tests/network_ports_listen.rs`
asserts it. The correction is narrower than it first looked, which is why
the section was rewritten rather than deleted: `network.ports` grants
*named* ports, and VS Code's supervisor picks its port at runtime, so the
general gap closed while this specific consumer's did not. Two documents
had drifted in opposite directions — one claiming an editor works, one
claiming the mechanism it needs does not exist — and neither was right.

**Then the release audit's own leftovers found a real defect, and the
route to it is the point.** Three unit tests had been failing on this
devcontainer and were written off as environmental — the `nix-daemon` is
not running here, and no `sudo` exists to start it. Two of them failed in
a shape that does not match "the host is broken": they expected a refusal
and got `Ok`. Chasing that found the devbox provider swallowing devbox's
exit status entirely.

The capture was one shell command,
`sh -c 'eval "$(devbox shellenv --pure)" && env -0'`, followed by a check
of the shell's status. **Command substitution does not propagate status.**
A devbox that failed printed nothing, `eval ""` succeeded, `env -0`
succeeded, and the shell exited 0 — so the status check was unreachable
for the only failure it was written to catch, and `resolve` returned `Ok`
with an environment containing nothing but `PWD`. `up` would have built a
sandbox with none of the project's tooling in it and reported success:
precisely the "never let it pass silently" rule this repository states for
providers, broken by a shell idiom rather than by a decision. Now two
steps — devbox runs as its own process so its status is seen, and only its
output is eval'd — plus a refusal for the case that check still cannot
see, a devbox that exits 0 having printed nothing.

**The tests' guards were the same mistake one level up.** They checked
`flox --version`, `flox init`, `nix flake --help`, `devbox version` — all
of which succeed with an unreachable store, none of which is the
capability the tests need. So a host that could build nothing reported
~80 e2e failures that read as devcroft regressions, which is how the
provider defect above stayed hidden inside noise for a whole release
audit. `provider::host_can_build_nix_closures()` now probes the daemon
socket and is shared by every one of them; a missing socket counts as
usable, since a single-user store has none and the safe direction for a
skip guard is to run the test.

Two of those guards were worse than merely wrong.
`tests/unix_socket_not_mediated.rs` asserts an open security gap and told
its reader that a failure means "the gap has closed and those docs need
correcting" — but a socket file with no daemon behind it produces exactly
that failure, so a dead daemon would have reported a boundary hole as
fixed while it stood wide open. It now connects from outside the sandbox
first, which turns the assertion into the implication it always meant:
reachable out here, therefore it must not be reachable in there. And
`tests/symlink_escape_cli.rs` guarded on `flox init`, which writes a
manifest without building anything, so `up` failed at layer `provider`
before reaching the policy check and the test reported the escape as
un-refused — a false accusation against code that was working.

The general lesson is about where a test's *evidence* comes from. All
three of these had a guard, and all three guards tested the presence of a
tool rather than the property the test's conclusion depends on. A green
suite here is still not a suite that ran: `cargo test -- --nocapture |
grep skipping` is what says which.

**And running the packaged binary — rather than inspecting the package —
found the last one.** `devcroft --help` did not exist. It answered
`unknown command "--help"`, and so did `--version`, on a CLI whose own
crate docs tell readers to depend on "the `devcroft` binary and its
documented command surface (`devcroft --help`, and the README)". The
fallback message pointed at "the cli spec", a file that ships in the
repository and not in the crate.

Every audit before this one had read the package: file counts, sizes,
licenses, what would be installed. None had *run* what it produced, which
is why the first thing a new user does — ask the tool what it can do —
was the one path nothing covered. `tests/cli_help_and_version.rs` now
pins it, and needs no provider, sandbox or kernel feature, so unlike most
of this suite it can never self-skip.

**The same probe-the-binary mistake had a third instance, in the one
command whose job is to catch it.** `doctor` reported "all checks passed"
on the host where every `up` was failing — its flox, nix and devbox checks
are each satisfied without a store, and nothing looked at the store they
all build through. It now checks that once, as the shared substrate it is,
and fails on it, because an unreachable daemon breaks all three providers
rather than one optional capability. A *missing* socket stays silent: a
single-user store has none and builds fine.

Three instances in one audit — the provider capture, the test guards, and
`doctor` itself — is enough to call it a pattern rather than three bugs.
Each one asked whether a tool was present and reported the answer as
though it had asked whether the tool would work. The file already carried
the lesson in prose, twice, next to code that did not follow it.

**The first macOS CI run hung for six hours, and the test that hung was
asserting the wrong thing about macOS.** `tests/unix_socket_not_mediated.rs`
starts a listener thread, runs a sandboxed probe against the socket, and
joins the thread. On Linux the probe connects, so the join returns. On
macOS the probe was refused, nothing ever arrived, and `accept()` blocked
forever — a *failing* assertion turned into a hung process, which no
timeout caught because the workflow set none and GitHub's own ceiling is
six hours. Two independent defects, and both are worth naming separately:
a test that cannot fail is not a test, and a CI job with no
`timeout-minutes` converts any such test into a full runner day. The
accept is now bounded, every job carries a timeout, and the two full
`cargo test` runs the workflow used to do — the second one only to grep
its output for skip lines — are one run through `tee`.

Then the interesting half. The obvious reading of the refusal was "Seatbelt
mediates AF_UNIX, so the gap is Linux-only", and that reading was one
commit away from being published in `docs/known-gaps.md`. It is wrong. The
probe path was `/tmp/<dir>/p.sock`; `/tmp` on macOS is a symlink to
`/private/tmp`, Seatbelt evaluates the path as written, and it was the
ungranted symlink traversal that got `Operation not permitted`. The *same
socket* named `/private/tmp/<dir>/p.sock` connects, with the policy
granting only cwd. So the gap is not Linux-shaped at all: both backends
leave AF_UNIX outside the policy, and `docs/threat-model.md` and
`docs/known-gaps.md` now say so. The test canonicalizes its socket
directory, which is the only reason the second measurement was possible to
take at all.

The pattern is the one this file already records twice: a probe that
answers a *different question* than the one asked, and reads as an answer
to the intended one. "Can the sandbox reach this socket" was measured by a
path that first had to traverse something else the sandbox could not
reach.

**Two loopback addresses is a host capability, not a given.** The same CI
work surfaced `tests/egress_proxy_e2e.rs` panicking on macOS at
`TcpListener::bind("127.0.0.3:0")` with `AddrNotAvailable`. Linux assigns
the whole of `127.0.0.0/8` to `lo`; macOS assigns `127.0.0.1` and wants an
explicit `ifconfig lo0 alias` for anything else. The test needs a second
loopback address because `up_process` puts `127.0.0.1` in `NO_PROXY`, so
it is not a detail that can be dropped — it now self-skips naming the
`sudo ifconfig lo0 alias 127.0.0.3 up` that would enable it, like every
other capability guard in the suite.

**A denial test that failed on macOS turned out to be right about the
sandbox and wrong about the platform.**
`a_real_build_succeeds_from_the_devbox_closure_with_the_host_toolchain_denied`
asserts that `/usr/bin/gcc` cannot run inside a devbox sandbox. On macOS it
ran — and printed `gcc (GCC) 16.2.0`, which is not what `/usr/bin/gcc`
prints on this host at all (`Apple clang version 17.0.0`). Two separate
facts stacked into one confusing failure. First, macOS's `/usr/bin/gcc` is
a stub that dispatches to whatever toolchain it finds, and inside the
sandbox that is the closure's gcc — so the *output* was closure tooling
while the *exec* was a host binary. Second, and the real finding: Seatbelt
does not mediate exec at all. nono's macOS profile emits an unconditional
`(allow process-exec*)`, so every host binary runs inside a macOS sandbox,
while reads of the same path stay denied — `/bin/ls` runs and lists the
project, `ls -l /usr/bin/gcc` is `Operation not permitted`.

So `own-policy-baseline`'s measurement ("a build succeeds from the closure
with `/usr/bin/gcc` and `/bin/ls` denied") is a Linux measurement, and the
closure-tier guarantee is enforced on Linux and cooperative on macOS. That
is now in `docs/known-gaps.md` rather than implied by a test that only ever
ran on one platform. The test probes exec mediation — does `/bin/ls` run? —
and skips where there is none, so it resumes asserting by itself if nono or
macOS ever narrows that rule. The same session's guards say the same thing
in three places now: gate on the capability, never on the platform or the
binary.

**Four macOS hook failures, one cause: a grant is per-spelling there, not
per-directory.** `the_hook_runs_inside_the_sandbox_instead` failed with
`hook \`activation\` failed: Operation not permitted`, and three
`lifecycle_hooks` tests failed the same way. Seatbelt compares paths as
written; `/var` and `/tmp` are symlinks; `std::env::temp_dir()` on macOS is
`/var/folders/…`. So a sandbox built from that string could not even spawn
a hook with that cwd, while the identical spawn at the `/private/var/…`
spelling worked — measured both ways with a throwaway probe against the
library directly, which is what separated "devcroft's policy is wrong" from
"the two sides are naming the same directory differently".

`up` now resolves the project root once, up front, so the grant,
`Meta.project_root` and every spawn cwd agree on the spelling the backend
compares against. That fixed all four. The CLI never had the bug —
`current_dir()` hands it a resolved path — so this only ever bit callers
that pass a root of their own, which is the whole integration suite. Worth
noting how it was hiding: on Linux none of it exists, because Landlock
works on inodes.

The one part `up` cannot fix is a path a project *writes down*: a hook
naming `/var/folders/…/marker` is denied under a policy granting
`/private/var/folders/…`, because the two are different strings to
Seatbelt. The flox test's helper now builds its project root resolved, for
exactly the reason `tests/unix_socket_not_mediated.rs` does — third time
this session that a macOS symlink turned a working policy into a false
failure.

**Running the suite on a Mac for the first time found four platform gaps,
not four broken tests.** Once the path-spelling failures were out of the
way, what was left divided cleanly, and none of it was visible from
Linux:

- **Supervised services never worked on macOS.** process-compose binds a
  unix socket inside the sandbox; Seatbelt's `(deny network*)` covers
  AF_UNIX bind, so it failed with `listen unix …: bind: operation not
  permitted` and the sandbox came up supervising nothing. Landlock cannot
  express AF_UNIX at all, so on Linux there was nothing to notice. The
  policy now carries a `unix_socket_bind` axis, folded in at `up` exactly
  the way provider store grants and the proxy port are — and rendered,
  because a rule the keeper holds that `policy --render` cannot show is
  the one thing the policy invariant forbids.
- **Every pty session failed.** `openpty` opens `/dev/ptmx` and then the
  slave it returns, and only the former was granted. The macOS baseline
  entry was a Linux inference — its own comment said "not independently
  live-verified" — and the verification found it insufficient. `/dev` is
  granted there now, which is broader than anyone would choose; the
  narrow fix belongs upstream, since nono already special-cases the pty
  slaves for ioctl and just needs the matching read/write rule.
- **`network.ports` is not a bind limit there.** Landlock scopes bind by
  port; Seatbelt has no such rule, so nono emits a blanket
  `(allow network-bind)` and any port binds.
- **Exec is not mediated at all**, as recorded earlier in this file.

The last two are now surfaced rather than only documented, but not in the
same place, and the difference was learned by getting it wrong first.
`up`'s degraded warnings are all of one shape — *this manifest asked for
something this host cannot enforce* — so the port one belongs there, gated
on a manifest actually declaring ports. Exec mediation has no such gate:
nothing requests it, nothing avoids it, and warning about it at `up` fired
on every run of every project and broke the two tests that pin "an
unremarkable manifest warns about nothing". It moved to `doctor`, whose
whole job is reporting what this host can and cannot do. That invariant — "degraded capabilities
are surfaced, never silent" — had exactly one instance for the whole
project's life, which made it easy to read as a statement about one
feature rather than a rule. It is a rule.

Worth stating plainly: every one of these was a *false negative in the
docs*, not just in the tests. `own-policy-baseline`'s measurements,
`network.ports`' semantics and the services feature were all described in
platform-neutral language on the strength of Linux-only measurement. The
tests were the only reason any of it surfaced, and only because someone
ran them somewhere new.

---

**devenv, the fourth provider, and a measurement gate that earned its
keep (`add-devenv-provider`).** The change was written with a task group
0 that forbade any code until nine questions were measured against a real
devenv. Four of the answers contradicted the proposal that ordered them.

The entry-point table held: `devenv build shell`, `devenv info` and
`devenv eval <attr>` run `enterShell` zero times; `devenv direnv-export`
runs it once; `devenv shell -- <cmd>` runs it **twice**, under a clean
environment as well as a dirty one, which remains unexplained. So devenv
qualifies on criterion 4, and it does so more cheaply than flox: the
hook-free split exists upstream, where flox needed devcroft to derive a
hook-free copy of the environment it builds itself.

What did not hold was the assumption underneath all of it — that the
hook-free environment would be the real one minus the hook. **It is
not, in either direction: 103 keys against 69.** `devenv build shell`
returns the environment of the derivation that *builds* the dev shell, so
the capture carries `HOME=/homeless-shelter`, `SSL_CERT_FILE` and
`NIX_SSL_CERT_FILE` pointed at `/no-cert-file.crt`, `TMPDIR` and its three
aliases pointed inside a Nix build tree, and 34 more builder names (`out`,
`stdenv`, `buildInputs`, `phases`, `shellHook`). Injecting that would
produce a sandbox with no home directory and no working TLS, failing in
ways that read as devcroft bugs rather than as a capture that was too
wide. devcroft filters them.

The tempting shortcut there is devenv's own list: `enterShell` opens by
unsetting 26 of those names. It does not work, for a reason worth
recording — the hook runs in its own shell inside the sandbox, so its
`unset` never reaches the environment the keeper injects into every
session — and the list omits `HOME` and the certificate paths anyway.
Filtering `HOME` also had to be done by *resetting it to the baseline
value* rather than removing it, since a removed baseline key becomes an
active `unset` in the keeper, which would leave every session with no
`HOME` at all.

The six keys the hook-free route *lacks* turned out to be the reassuring
half: `IN_NIX_SHELL` and `MANPATH` are exported by `enterShell` itself,
which devcroft already runs inside the sandbox. The hole is exactly the
part the hook fills.

**And `devenv build shell` writes `devenv.lock` when a project has
none** — it resolves and locks rather than refusing. The lockfile
precondition therefore had to move *before* capture rather than being
left to the byte comparison after it, or the first `up` of an unlocked
project would have chosen input revisions at `up`, through the very route
chosen to prevent that. With the lockfile present, capture touches
exactly one path in the project tree: `.devenv/nix-eval-cache.db`.

**What the end-to-end tests found that the unit tests could not.** The
first e2e run failed seven of ten tests on `keeper: hook 'activation'
failed`. The cause was not devenv and not the provider: devenv's
generated preamble does `mkdir -p /tmp/devenv-<hash>`, and on macOS a
sandbox denies `/tmp` while allowing `/private/tmp` — the symlinked-grant
gap already recorded in known-gaps.md, whose entry named a flox hook as
the case that surfaced it. devenv's preamble is a second, and this one
belongs to every project rather than to a user's own code. The test
fixture had the same bug in its own hook, for the same reason:
`std::env::temp_dir()` on macOS hands back `/var/folders/…`, the
symlinked spelling of a path the policy granted canonically.

Worth separating, because the two look alike in a failure log: the
fixture's use was a test bug and was fixed; devenv's is a real gap and
was recorded, not worked around.

---

**Services for devenv, and a measured "no" for devbox
(`add-devenv-services`).** Two changes had been sitting on the same
deferred question — are a provider's service declarations a *contract*,
or only generated output? `add-flox-services` had refused flox's own
generated `service-config.yaml` on exactly that ground, so the question
was not rhetorical. Measured for both providers at once. They came back
opposite.

devenv passes: `devenv eval processes` returns every declared process as
normalized JSON and runs `enterShell` zero times, and the declarations
come from a documented option in `devenv.nix`.

devbox fails three ways, and the third is the one that settles it.
`devbox.json` has no service schema at all; plugin services arrive as
generated per-plugin `process-compose.yaml` files under a cache
directory; and **`devbox services ls` executes `shell.init_hook`** —
measured with a sentinel, against `devbox install` and `shellenv --pure`
as zero-execution controls. Enumerating devbox's services host-side runs
project code, on the one path support would need. That is not "not yet
supported"; it fails the qualification test, and it is recorded in
decisions.md as such.

**The measurement gate caught a design error again, and it was the
interesting kind.** The design mapped devenv's `before`/`after` onto
service dependencies — the obvious reading of the field names. They are
not process references: they are edges in devenv's *task* graph, whose
nodes are things like `devenv:enterShell` and `devenv:processes:<name>`.
And devenv validates neither. Measured both spellings: `after = [ "web" ]`
evaluates without error and produces **no edge at all**, while
`after = [ "devenv:processes:web" ]` produces it, visible in
`devenv tasks list`.

So the obvious mapping would have had devcroft honour an ordering devenv
ignores — the same project behaving differently under the two tools,
with devcroft the *more* featureful of the pair. For a tool whose job is
to run the project's own environment faithfully, that is the wrong
direction to be wrong in. Only the qualified spelling is carried; the
bare name is refused with a message saying devenv creates no ordering
from it.

**A decision that looked like a reversal and was not.** `render_config`
wrote `availability.restart = "no"` unconditionally, from
`add-flox-services`: a flapping database is worse than a visibly dead
one. devenv declares a restart policy, defaulting to `on_failure`. The
resolution came from reading what the earlier decision had actually
settled — it was made when *no* provider declared a restart policy, so
it chose devcroft's default in the absence of a declaration, not an
override of one. A provider declaring nothing still gets `no`; one that
declares gets what it declared. The flox side is pinned by a golden
rendered config, checked against the commit before `ServiceDecl` grew
and byte-identical.

**And a small bug found by writing the test rather than the feature.**
The refusal for "your provider cannot run these services" named `nix`
unconditionally — so a devbox user was told their provider was one they
had not written. It had gone unasserted because every test of that path
needed flox *and* nix *and* a reachable store, and skipped on most
hosts. The replacement test reads a flox manifest fixture off disk and
needs no tooling at all, so it can never self-skip.

---

**A rejection that was right for a misranked reason, corrected.** The
devbox-services entry listed three measured findings and called the third
decisive: `devbox services ls` executes `shell.init_hook`, so enumerating
services host-side runs project code. The measurement was sound; the
ranking was not. Asked whether *any* workaround existed, the honest check
produced one in a minute — `devbox install` alone, zero hook executions,
already writes a complete and readable
`.devbox/virtenv/<plugin>/process-compose.yaml`, and reading a file
executes nothing. Reason 3 excludes one route, not every route.

That matters beyond tidiness, because devcroft had already decided the
general case the other way: `add-devenv-provider` accepted consuming an
artifact devenv documents as an internal implementation detail, reasoning
that every documented route ran project code so the alternative was not a
better contract but abandoning criterion 4. Applied to devbox services,
the same test points at acceptance. The arguments that survive are
narrower than the original entry implied — the generated files hold the
*plugin author's* definitions rather than the project's, and there is one
format per plugin rather than one upstream to track — and the tempting
third argument, that devenv capture is load-bearing where devbox services
are optional, is a judgement of value rather than a property and is not
leaned on.

So the entry now says what it is: a decision about what counts as a
declaration, written to be argued with, with the cost of reconsidering
measured rather than summarized. A YAML dependency would be needed
(devcroft has none, and emits JSON precisely to avoid one).
`postgresql` declares a `readiness_probe` and `redis` does not, so the
most common devbox service would fail until readiness translation exists.
And the blocker that seemed most likely — whether the plugins' commands
would find the variables they reference — is not one: `shellenv --pure`
carries `PGDATA`, `PGHOST`, `REDIS_CONF` and `REDIS_PORT`.

The useful sequencing fell out of that: **readiness probes are a shared
prerequisite**. They are the refused field most likely to be wanted next
for devenv, process-compose supports them natively, and building them
turns devbox from "can it be done" into a much smaller step whose only
remaining question is the one worth actually arguing about.

---

**A one-line fix that the gate found, and that verification then
narrowed (`fix-symlinked-grant-spelling`).** The published gap was that a
sandbox denies the spelling of a path it granted: devcroft canonicalizes
grants, so a manifest saying `/tmp/proj` compiles to `/private/tmp/proj`
and `/tmp/proj` is then refused. The proposal's design was to emit both
spellings from devcroft.

Group 0 replaced that design with something smaller. The backend library
*already* emits a rule for each spelling — `FsCapability` keeps
`original` beside `resolved`, and nono's macOS emission has the comment
"If the original path differs (e.g. `/tmp` vs `/private/tmp`), emit a
rule for the original too". The branch never fired because devcroft
canonicalized one step before the call, making `original == resolved`.
devcroft was defeating a mechanism the library already had. The fix is to
stop canonicalizing before handing the path over; `allow_path`
canonicalizes itself, atomically and without a separate `exists()` check,
by its own documented design.

Verified A/B by recreating one sandbox with and without the change,
against a manifest granting `/tmp/dcspell-probe`: before, writing through
`/tmp/…` was denied while `/private/tmp/…` worked; after, both work.

**Then the same verification falsified one of the proposal's own success
criteria**, which had claimed devenv's generated `enterShell` preamble
would stop failing. It does not, identically. `mkdir -p
/tmp/devenv-<hash>` fails on `/tmp` itself, which no manifest grants — it
comes from the backend's baseline group set, whose paths devcroft neither
chooses nor spells. The flox case and the devenv case had been recorded
as two instances of one gap; they are two different bugs wearing one
symptom, and only the first was devcroft's to fix. known-gaps.md now says
"half fixed" and keeps them apart.

A smaller thing worth keeping, because the test found it rather than the
author: the resolver's unit test asserts that a path with no symlink in
it resolves to itself — and failed, because on macOS the scratch root is
*itself* under `/var/folders` → `/private/var`. Every grant diverges
there. The control had to be rebuilt against a canonicalized root to
assert anything, and the failure was the useful part.

---

**Readiness probes, and the refusal that came off the list first
(`add-service-readiness`).** `add-devenv-services` refused eight of
devenv's process fields. Seven of them fail honestly — the user asked for
something devcroft does not do and is told so. Readiness was different in
kind, and that is why it was the first to be built: a service with a
probe reports healthy when the probe passes, and the same service without
one reports healthy the moment it is spawned. Carry the declaration
wrongly and a dependent starts against a database still opening its
socket.

devenv's schema was read from its own `src/modules/lib/ready.nix` after
an earlier guess got it wrong in both spelling and shape
(`failureThreshold` for `failure_threshold`, `ready.http.path` for
`ready.http.get`). The trial-and-error route — feeding devenv wrong
attribute names and reading its "did you mean" hints — worked but was
slower than opening the module, which is the lesson worth keeping.

Everything but two fields maps onto process-compose. `notify` asks for
systemd's `READY=1` over `NOTIFY_SOCKET`, which the supervisor does not
speak; simulating it would mean devcroft inventing a probe's result.
`timeout` is an overall deadline where process-compose bounds *attempts*,
and approximating one with the other gives a different guarantee under
the same name — the failure mode every refusal in this area exists to
avoid.

The payoff is not carrying the probe, it is consulting it: `depends_on`
now emits `process_healthy` where the target declares readiness and stays
`process_started` where it does not. Not `process_healthy` everywhere —
against a target with no probe that waits on something the supervisor
never reports, which is a hang rather than an ordering. Carrying a
declaration nothing consults would have been bookkeeping.

A probe that never passes does not block `up`, which the `services`
capability already required of services generally. The alternative turns
one mistyped health path into a sandbox that never comes up and hides the
diagnosis behind a hang; reported state is the better failure.

This also spends the sequencing argument in devbox's entry.
`postgresql` — the most common devbox service — declares a readiness
probe where `redis` does not, so devbox support was gated on this
existing. It exists. What remains for devbox is a YAML dependency and the
question that was always the real one: whether a plugin author's service
definitions are the project's declarations.

---

**devbox services, built against the argument (`add-devbox-services`).**
The entry in decisions.md had been rewritten once already — a rejection
whose stated decisive reason turned out to rule out one route rather than
all of them — leaving a judgement rather than an impossibility: the
declarations are the plugin author's, not the project's. The owner
decided to build them anyway. The objection is kept in the entry, because
a decision made against a stated argument is worth being able to re-read.

The measurement gate moved two numbers a long way and found one bug.

**The dependency objection shrank.** Reading plugin configs needs a YAML
parser, which devcroft's tree did not have — zero YAML crates across 335
dependencies, because it emits JSON specifically to avoid a serializer.
Measured net additions: `serde_norway` +2, `serde_yaml` +2 but archived
upstream, `yaml-rust2` +4 — more, precisely because it shares none of
serde's dependencies. Two crates on 288 is a different order from the 141
and 116 this project has objected to before, and saying so matters:
leaving the earlier framing in place would have implied a cost that is
not there.

**The vocabulary was already covered.** Across `postgresql`, `redis`,
`nginx`, `mysql`, `valkey` and `caddy`, every field used maps onto
`ServiceDecl` as it stands. Readiness was the one gap and had just been
built — `postgresql` is the only one of the six that declares a probe,
and it is the most common devbox service, so without it the flagship case
would have failed on day one.

**And `.devbox/virtenv/` turned out to be stale cache rather than a
manifest.** Removing a package from `devbox.json` and re-running `devbox
install` leaves that plugin's directory *and its `process-compose.yaml`*
in place. A naive listing would have kept starting a postgres the project
had removed — every `up`, silently, forever. The declared package set
decides instead. A config with no declared package is *skipped* rather
than refused, which is the opposite of this area's usual instinct and is
right here: it is leftover cache, not a declaration devcroft failed to
understand, and refusing would make `up` fail until the user cleaned a
directory devbox owns.

The route never touches `devbox services ls`. A full `up` on a
`postgresql` project runs the project's `init_hook` zero times, measured
with a sentinel rather than argued from which command was chosen.

One design temptation worth recording as rejected: process-compose merges
repeated `-f` config files (measured), so devcroft could have handed the
plugin files straight to its own supervisor — no parser, no translation
loss at all. That would mean running services devcroft never read: unable
to list them in its own vocabulary, refuse a field it does not support,
or say what a sandbox is running except by asking the supervisor. It is
also exactly what `add-devenv-services` refused for devenv's
`process-compose` passthrough, and doing for devbox what was refused for
devenv would have left two opposite answers to one question in the
codebase. The cost of translating is one dependency; the cost of
forwarding is the seam.

**Two macOS gaps closed by a seam the library had all along — and the
entry that said otherwise was written without checking.** `docs/known-gaps.md`
carried "Host binaries execute on macOS" and "Interactive pty sessions are
refused on macOS" as upstream-only: the Seatbelt profile is the library's
to generate, the first said, and the second added that a per-session
`/dev/ttysNNN` needs a pattern rule no literal grant can express. Both
diagnoses were right and both conclusions were wrong. `nono` has had
`CapabilitySet::platform_rule` since before the version devcroft pins,
and it emits those rules *after* everything it generates — deliberately,
so a targeted deny wins under last-rule-wins. That is the whole
mechanism: `(deny process-exec*)` followed by one allow per read grant
gives macOS Landlock's own exec semantics, and one regex rule — the
library's own pattern, borrowed from its `file-ioctl` line — lets a
session open its pty slave. Each was proven with its control: the host
gcc assertion in `tests/devbox_provider_e2e.rs` and the pty session in
`tests/shell_up.rs`, un-gated on macOS, pass with the rules and fail
without them.

The order of discovery is the useful part. The first plan was upstream:
a typed `ProcessExecMode` in the library, implemented and tested on a
branch, with the measurement that Seatbelt refuses a second
`sandbox_init()` (so there is no macOS analogue of the library's
Linux-only `restrict_execute` layer — the rule has to be in the one
profile). The seam was found only afterwards, while checking whether the
*other* upstream draft — System V IPC for PostgreSQL — followed the
library's issue template. Its "What have you tried instead?" field had
no honest answer, because the draft claimed *"no value of any public API"*
could grant it, and `platform_rule("(allow ipc-sysv-shm)")` can. One
template field exposed a false premise in a document this project had
been treating as settled. Both drafts are rewritten: each now names the
raw rule as the workaround it is and asks for the typed form on its own
merits. The typed exec mode is still worth upstreaming — a consumer
should not need to know the last-rule-wins detail — but as a
convenience, not as the only fix, which is a weaker claim and a true one.

**CI split per provider, and seven dispatched runs that each found
something real.** The single `e2e-linux` job (flox + devbox on one
runner, flox's nix serving the nix provider, no devenv) became an `e2e`
matrix over flox, nix, devbox and devenv, each installing only its own
tooling and selecting tests by *availability* — every e2e test already
self-skips without its provider, and the fixture-driven ones take
`DEVCROFT_TEST_PROVIDER` — rather than by a hand-kept list of binaries
that would rot. The provider-free `test` job selects the nix-free `test`
row explicitly, because the fixture's default row is a real nix closure
and an unavailable *default* row fails by design: without that, all
seven fixture-driven binaries panicked on a runner with no store, on
both OSes, and had been doing so in the previous workflow too.

Then the runs. Every one below was measured on GitHub's `ubuntu-latest`
and none was visible from the macOS host or the Docker devcontainer this
project had been measured on:

- **Ubuntu 24.04 refuses unprivileged user namespaces** by AppArmor
  default, and every Linux `up` needs one since `add-mount-isolation`.
  Docker's profile allows it, so the devcontainer never said. One sysctl
  step per Linux leg.
- **`/dev/ptmx` had been lost in a merge.** `main` had granted it on
  Linux (d26a9c9: devtmpfs hosts have a device node where Docker has a
  symlink); the merge took `dev`'s version of the file. Re-applied — and
  the re-application broke every view (the grants loop bound the device,
  then `setup_dev`'s `File::create` on it was an `open(2)` of ptmx), and
  the fix for *that* left `openpty` failing with a bare `ENOENT` that
  took two more runs to name: the kernel cannot open a ptmx that is a
  single-file bind mount at all (`path_pts` needs the node's parent
  inside the node's own mount — its own comment calls the shape
  unsupported), and a symlink to the host's `/dev/pts/ptmx` would meet
  Ubuntu's `ptmxmode=000` with host root unmapped. The view now mounts
  its own devpts instance and symlinks `ptmx -> pts/ptmx`: the container
  shape, which is why Docker never showed any of it.
- **`filesystem.read = ["/tmp"]` no longer means read-only**, because
  the baseline grants `/tmp` read-write on every platform since the macOS
  temp-dir fix, and grants compose as a union. `tests/tmp_grant_ordering.rs`
  had pinned the read-only case; it pins the union now, and the view
  computes the widest mode explicitly rather than taking the first grant
  in list order. Whether a manifest should be able to narrow a baseline
  grant is `own-policy-baseline`'s question, left open there.
- **A golden recorded on macOS** (`tests/provider_addition_is_inert.rs`)
  had never passed on Linux; the baseline is platform-split. One golden
  per platform.
- **"Unreachable" has two shapes** — Seatbelt's `Operation not
  permitted`, the mount view's `No such file or directory` — and
  `tests/sandbox_environment.rs` had asserted only the first, which
  GitHub's runners (no `~/.ssh`) exposed.
- **Three errors had no context**: the view's construction, the keeper's
  spawn, and the pty assertions all reported a bare errno. Each now says
  which step and which path; the pty diagnosis above needed all three.

What CI could not settle: the devenv leg's `devenv_capture_contract`,
where `devenv build shell` fails in nix's *evaluation* of
`devenv-nixpkgs/rolling` (`setup-hook.sh is not valid`) under
install-nix-action's daemon plus devenv's bundled evaluator. The
provider's own e2e passes 15/15 on the same runner. That leg alone stays
non-blocking, with the finding written where the next reader will look.

**A read-only grant on a `nosuid` mount failed every view (found through
fleet, 2026-09-26).** Fleet's tests grant `/proc` read, so an agent can be
inspected from inside, and `construct_view` refused it with a bare `EPERM`.
The cause was general. Inside a user namespace, an inherited mount's
`nosuid`, `nodev`, `noexec` and atime flags are locked: a remount may add a
restriction but not drop one, and `remount_readonly` named only
`MS_RDONLY`, which drops the rest. Measured through `__mount_view_probe`: a
`filesystem.read` of `/dev/shm` failed the same way, `/usr/share` (no
locked flags) worked. So `up` failed for any manifest that read a path on
such a mount (`/proc`, `/dev/shm`, `/run`, a host `/tmp` mounted
`nosuid`). Nothing had caught it because every grant tested lived on the
root filesystem. The remount now carries the flags `statvfs` reports, as
bubblewrap does; `tests/mount_locked_flags.rs` fails without it.

**The same work settled where fleet's Landlock ruleset is built, by
measurement rather than argument.** D2 had it built in the supervisor and
carried across the clone as prepared fds. The helper applies it after the
view instead. As a mutant, preparing the ruleset (`prepare_landlock_with_abi`,
which opens the rule fds) before `construct_view` fails two tests: the
view's private `/tmp` is refused, and a `/proc` grant lands on the host's
procfs rather than the agent's fresh one. Two things that looked like
evidence were not. nono adds no `/proc` rules of its own (0 of 12 for a
real plan), so `/proc/self` was never the reason. And moving only
`to_capability_set` earlier changes nothing, because nono opens the rule
fds inside `apply`: that first mutant passed, and it tested nothing.

**Three file-descriptor leaks, found by giving fleet agents egress
(2026-09-26).** One of them was in the shipped `up`.

- **Every session inherited the keeper's control and SSH listeners.** `up`
  clears FD_CLOEXEC on both so the keeper can inherit them, and nothing set
  it back, so every hook, service and session got fds 5 and 6 (measured
  from inside a session). Project code could then `accept()` a later
  `devcroft exec` or `shell` meant for the keeper, over a protocol whose
  only boundary is the socket's permissions. The keeper now marks both
  close-on-exec before anything it runs could inherit them. The fleet
  egress test asserts that a session holds no socket, and it fails
  without the fix.
- **`proxy::spawn` leaked its listeners into the caller.** It
  `std::mem::forget`s them after the spawn, with CLOEXEC cleared. In `up`,
  a one-shot process, that was harmless. In a fleet supervisor, every agent
  started afterwards would have inherited the previous agent's proxy
  listeners. They are now dropped, since `spawn` returns only after the
  exec, and the init helper closes every fd above the ones it was given, as
  a second line. A test leaks an fd on purpose. The first version leaked
  fd 3, which the clone's own `dup2` plan overwrote, so it passed with the
  defence removed. It now leaks at fd 200 and catches that.
- **`dup2(fd, fd)` is a no-op.** The helper binds the keeper's egress relay
  before restricting (a restricted keeper cannot bind it). With fds 0–6
  in use, `bind` returned 7, the number wanted, so `dup2` did nothing, left
  CLOEXEC set, and dropping the listener closed the relay. The keeper then
  found an eventfd at that number, and every agent's egress was refused.

**Two fleet bugs that only appeared under parallel load (2026-09-27).**
Both were found by running the whole fleet suite in a loop, and both first
looked like flaky tests.

- **Handing a listener to a child.** The first fix for the proxy leak
  (above) cleared CLOEXEC in the supervisor and then spawned. With other
  threads forking, that window let unrelated children keep the listener
  for good: a stopped agent's host port stayed bound after its forwarder
  died. The second version passed each fd to the child at a fixed number
  (`dup2` to 3, 4) in `pre_exec`. In a busy process that number was
  sometimes another fd the child still needed. One run caught the dead
  forwarder as a zombie with exit code 13, in the test's own cgroup: its
  `cgroup.procs` fd had been 3, its self-attach wrote into a listening
  socket, and SIGPIPE killed it. Where the fd was `std`'s exec-error pipe
  instead, `spawn` returned success for a child that then died. The fix
  that held clears CLOEXEC in the child and moves nothing
  (`lifecycle::pass_fds`): 0 failures in 60 runs, against about 1 in 15.
- **"Running" is not "ready".** `fleet up` reported a service that exits
  with 3 as ready. Measured on process-compose 1.116.0, such a service is
  caught as `Running` before it dies, and without a probe, running counted
  as ready. A service without a probe must now stay up for a second
  first, which catches the commonest failure, a service that dies at start.

**An adversarial review of the fleet (2026-09-28): eight findings, all
real.** The review's own run could not confirm the lifecycle ones: every
cgroup case self-skipped there, and read as passing. Here they ran inside
the devcontainer's delegated subtree, and each fix has a mutant that fails
its test. Full list in `add-linux-agent-fleet` tasks.md §2d. Three are
worth knowing beyond fleet.

- **"Released at exit" had meant "released at the next command".** An
  agent's egress proxy and port forwarders died only when a later `ls` or
  `stop` reconciled and killed their leaf. So a crashed agent's host ports
  stayed allocated to nothing until someone looked, and a crash during
  start orphaned them with no record naming them at all. The fix is not a
  watcher but a pipe nobody writes to (`fleet::lifeline`). The agent's
  PID 1 holds the write end, and PID 1's exit is by construction the
  agent's, since a PID namespace dies with its init. The supervisor holds
  the only other write end until PID 1 has one, so the same EOF covers a
  supervisor that dies mid-start.
- **Keying state by sandbox name needs the same guard twice.** `up` already
  refused a sandbox recorded for another project root (two worktrees share
  a committed name). Fleet keyed its state the same way without the check,
  and wrote `fleet.json` before looking at it, so a second checkout's
  `fleet up` moved the fleet onto its own cgroup root.
- **A spec can go stale against its own design.** The design's measured
  D9 re-derivation found the route-less namespace is the egress boundary
  and the seccomp filter unnecessary without a route. The spec kept
  requiring the filter, so the shipped implementation failed its own
  specification while every test passed. It is now rewritten around the
  invariant, with the filter conditional on a topology that has a route.

**`why` inverted its answer inside the sandbox, and the host's rendering hid
a grant (2026-10-10, `fix-silent-policy-degradation`).** Inside a real
sandbox, `why --path /nix/store --op read` printed `DENIED`, exit 0, where
the host printed `ALLOWED provider:nix`. The change was written for an
`EPERM` on `meta.json`; on Linux today the cause is different and worse.
The mount view never contains the state dir, so the read fails with "not
found", the very answer a host with no sandbox gets, and no handling of the
error could tell the two apart. It is a fallthrough written for a legitimate
case, silently covering an illegitimate one that occurs only where it is
guaranteed to.

- **The sandbox now reads its own copy.** `up` writes its compiled policy,
  origins included, to `.devcroft/<name>/policy.json`, from the value the
  backend's plan comes from. Inside, the view reads it because `HOME` is
  that sandbox's own home, which devcroft sets.
- **Writing it exposed a host-side gap.** Diffing the two renderings of one
  live sandbox, the *inside* one was longer: it had the keeper binary's
  directory, which `up` grants and the host's reconstruction from `meta.json`
  never added. "Nothing goes to the backend that cannot be shown via
  `policy --render`" had been false on the host all along. The host now
  prefers the artifact when the record names its digest, and the two
  renderings are asserted byte-identical.
- **An incomplete answer says so.** An unreadable or malformed record
  (reported apart, since the fixes differ) gives `UNKNOWN` and exit 1, not
  a verdict; the no-sandbox answer is unchanged.

**`why --path` inverted for every absolute path in the project
(2026-11-05, `add-agent-workload` 6b.3).** Found while building the
denial hook on top of it: `why --path "$PWD/src" --op write` printed
`DENIED / not granted by any rule`, on the host and inside, for the
project's default grant. `why_path` compares a path with the rules as
written, and no written rule is absolute inside the project: the default
is `.`. Every test asked with a relative path, which is the one form that
matched. `why_resolved` resolves each rule first, `.` against the project
root and `~` against the host's home, as the backend does. Inside the
sandbox, the home `~` refers to is the host's, not the sandbox's own
`HOME`, so the policy artifact now records it.

**Two provisioning promises were not kept by `up`, and fleet kept one of
them all along (2026-11-05, `sandbox-provisioning` tasks 12 and 19).**
Both were found by measuring the claim rather than the mechanism.

- **Daemon authority.** The design's rule is that project code never holds
  the Nix daemon. The mount view enforced that only for what nobody granted:
  a manifest with `read = ["/nix/var/nix/daemon-socket"]` let a devenv
  `enterShell` query the daemon from provisioning (`Store URL: daemon`).
  Fleet refused that grant from its first version; `up` never had the
  check. It now shares fleet's (`policy::package_manager_authority`) and
  refuses at layer `config`. The same measurement showed that attribution
  told a hook which ran `nix build` to "grant what it needs", with `/nix/store
  (write)` as the path: the one grant the design forbids, offered as the
  remedy.
- **Provisioning's network.** Provisioning has no network outside its own
  proxy, but it took the runtime's decision about a namespace. Under
  `network.default = "allow"` the runtime asks for none, so the hook ran in
  the host's network namespace: Landlock closed TCP, nothing closed UDP, and
  nothing warned. It now gets a namespace of its own, and a warning where
  the host cannot give one.

**A confined devbox resolution was a cache hit, measured as a
qualification (2026-11-06, `sandbox-provisioning` task 3).** P6 recorded
that `devbox shellenv --pure` ran with the daemon hidden and no network,
byte-identical, and called devbox's split clean. Measuring the *trusted*
half, on a copy never resolved, showed why the confined run needed
neither: it read `.devbox/.nix-print-dev-env-cache` and ran `nix` only
for `--version`. Cold, the same command connects to the daemon and runs
`print-dev-env` and `profile install`. That is the trap P6 had already
recorded for devenv's evaluation cache, missed for the provider P6
qualified. The trusted half itself turned out small. It writes the
project's own directory, `/tmp` and a home that can be empty. It reads the
store, `/etc/ssl` and the host's `/usr`, plus `/etc/nix` for nix.
`design.md` P6a has the table.

**Hooks before services, measured with a margin (2026-11-06,
`fix-service-hook-ordering` group 2).** The fix moved the manifest's
hooks into the keeper ahead of `start_services_if_requested`, and the
activation script has since moved out of the keeper altogether, into
`__provision`. The test makes each hook spend a second before writing a
nanosecond timestamp, and the service writes one as it starts. Three runs
gave 45 to 71 ms after `post_create`. With the keeper's two calls swapped,
it read −974 ms. Two things about the first version of the test are worth
keeping. The keeper log's whole-second stamps cannot show a margin like
that at all. And the teardown check used `pgrep -f` on the service's
command string, which after `exec` is no longer any process's command
line, so it could never have reported a survivor. It also matched the
shell that ran the test.

**Inside its own user namespace, a session is root, and some services
refuse to run as root (2026-11-06, found by `fix-service-hook-ordering`
2.5).** Every sandbox with a network or PID namespace of its own maps
`0 <uid> 1` (`fleet::mount`, `fleet::netns`, `fleet::init`). The mapping
is needed for the setup itself: fleet's init helper keeps its
capabilities across `execve` only as uid 0, and `SECBIT_NOROOT` takes them
from what it starts. The session that inherits it reports `uid=0`. A
devbox mariadb project then fails at `mariadbd`: "Please consult the
Knowledge Base to find out how to run mysqld as root!". That applies to
every `network.default = "deny"` sandbox on Linux, which is the default.
postgres's `initdb` refuses root the same way, by its documentation, not
measured here. **Fixed the same day**
(`fleet::mount::return_to_host_identity`). Once the mounts,
`sethostname` and the loopback ioctl are done, a nested user namespace
maps the user's own uid back onto the setup's 0 (`<uid> 0 1`). This
happens in the init helper before Landlock, which would refuse the map
writes, and at the end of `up`'s pre-exec path. Nothing after that needs
a capability. Measured: the same mariadb project then answers `select
version()` from inside, once `network.ports = [3306]` is declared.
Without the port, Landlock's port filter refuses the bind, as it should.
`id` inside now matches the host's. `tests/up_pid_namespace.rs` asserts
the session's `$UID`/`$EUID`, and the host owner of a file it creates,
and read `"0 0"` with the call removed. Not exercised here: `up`'s
pre-exec path, taken only on a host that cannot mount a fresh procfs,
and fleet, whose tests need sudo. Both run the same function.
**One consequence, caught by the suite:** a hook that runs `nix build`
behaves differently as the user. As uid 0 it wrote into `/nix/store` and
was refused, and attribution named that as package-manager authority. As
the user, nix finds `/nix/var/nix` hidden, says `'/nix/var/nix' does not
exist`, and falls back to a chroot store in the sandbox's own home. That
message carries no errno, so attribution called the failure "the
script's own" (`a_hook_that_installs_a_package_is_told_to_declare_it`).
It now reads "does not exist" as a missing path, and the policy still
decides. Worth knowing: with `cache.nixos.org` in `[provisioning.network]
allow`, such a hook could realise packages into that private chroot
store. That is not daemon authority and not host-global, since it is the
sandbox's own home, but it is a slow way round declaring them.

**A failed `post_create` was never run again (2026-11-07, found by
`add-devbox-services` 2.3).** The rule is "once, after the first
successful `up`", and `up` implemented it as "only when the outcome is
`Started` or `Recreated`". The reasoning, written beside it, was that a
`Recovered` sandbox had been `Started` before, so the hook must have run.
It had run, and failed. A devbox postgres project whose `post_create =
"initdb"` failed exited 5. The next `up` printed "recovered from stale
state", exited 0, and reported a healthy keeper whose setup had never
completed. `Meta.post_create_pending` is now set before the keeper starts
and cleared once it answers, which it does only after its hooks succeed.
A recovery that finds it set runs `post_create` again. It defaults to
`false`, so sandboxes created before the field existed are not re-run.
`a_failed_post_create_runs_again_on_the_next_up` covers both halves:
the retry, and no second run once the hook has succeeded. It failed with
the flag ignored. Fleet is unaffected, since every agent is new and always
runs it.

**The view held no user, no `/bin/sh` and no `localhost` (2026-11-07,
found by `add-devbox-services` 2.3).** A devbox postgres project, with
sessions no longer root, still failed three more times, each for
something the mount view left out because nothing granted it. `initdb`
and `psql` could not look up uid 1000 (`/etc/passwd`). process-compose
had been logging `Failed get user` all along. `initdb` could not run
`postgres -V`, because `popen()` starts `/bin/sh` by absolute path. And
postgres could not listen on `localhost` (`/etc/hosts`), the same
failure `mysql_install_db` had hit as "hostname resolution"
(`add-devbox-services` 2c.3, recorded then as the sandbox working as
designed). None of them was a host file worth granting. The host's
`passwd` points tools at the real home, and its `/bin/sh` is a host
binary, which `own-policy-baseline` keeps out. So devcroft writes them
(`fleet::mount::Identity`): the user with their own ids, the sandbox's
home and devcroft's resolved shell; `localhost` and the hostname on
loopback; `/bin/sh` and `/usr/bin/env` as links into the closure. Each
one is a read rule with origin `identity`, because Landlock binds rules
to inodes and needs one for a file only the view contains. That also
makes them visible in `policy --render`. A path the manifest grants is
left as the host's. Measured afterwards: the postgres project comes up
ready and answers a query (`a_postgres_service_comes_up_ready_and_answers_from_inside`,
which fails in 1.5 s with the identity turned off), and the mariadb
project needs no grant beyond its port. Two further findings on the way.
`up`'s `status` dropped readiness, which fleet's showed, so a postgres
whose `pg_isready` had not passed read the same as one that had. It now
says `, ready` / `, not ready`. And `devbox install` creates `$PGDATA`
empty, so a `post_create` guarded by `[ -d "$PGDATA" ]` skips `initdb` on
the first `up`. Fleet agents do not get the identity yet (their `View`
passes `None`); that is an `add-linux-agent-fleet` task, because fleet's
tests need sudo.

**Every sandbox ever named left a lock file behind (2026-11-08).** One
development machine's data dir held 1768 entries: 1646 `<name>.lock` files
with no sandbox, and 60 state dirs from tests. `StatePaths::new` puts the
lifecycle lock *beside* the sandbox's root on purpose, so an `up` that
fails before creating the root leaves no directory, and `rm` deletes only
the root. So nothing ever removed the lock. Unlinking a `flock`ed file is
only safe if a waiter cannot end up holding a lock on the unlinked inode
while a newcomer locks a fresh file, so `acquire_lifecycle_lock` now
re-checks, after its `flock`, that the path still names the inode it
locked, and retries if not. `rm`, and an `up` or `down` that ends with no
root, then remove the lock while holding it. Both halves fail their test
with the fix removed
(`a_waiter_on_a_removed_lock_ends_up_holding_the_file_at_the_path`,
`rm_removes_the_lock_that_lives_beside_the_root`). The two tests still
leaking state dirs, the egress proxy's recovery test (`down` but never
`rm`) and `symlink_escape_cli` (a refused `up` still writes `meta.json`),
now remove their sandbox on every exit.

**`remove-manifest-filesystem` pre-removal evidence (2026-12-06, macOS ARM64 / Seatbelt).**
Measured against `dev` (`e836857`) before removing `[filesystem]` (design
D3, D4, D10; Linux Landlock and mount view not measured on this host):

- **Task 1.1 (no non-empty `filesystem.deny` compiles):**
  `tests/filesystem_deny_never_compiles.rs` (`3 passed, 0 failed` on
  macOS ARM64) confirms every placement fails at layer `config` (exit code 2)
  in both `devcroft up` and `devcroft policy --render`:
  - outside every grant (`allow = ["."], deny = ["/opt/outside"]`): refused
    at parse (`is never granted by allow or read`, `UselessDeny`);
  - nested in a grant (`allow = ["."], deny = ["secrets"]`): refused with
    `cannot sit inside allow/read grant` / `falls inside the broader grant`
    (`DenyOverlapsAllow`);
  - exact match (`allow = [".", "/tmp"], deny = ["/tmp"]` and `allow = ["."],
    deny = ["."]`) : refused identically (`DenyOverlapsAllow`).
- **Task 1.2 (project root overlapping baseline denials, macOS ARM64 / Seatbelt, offline `flox` row):**
  - *Test `HOME` as project root (with `.ssh/id_rsa`, and fresh without
    `.ssh` or data dir):* `up` already fails before keeper start at layer
    `config` (exit code 2) because `artifact_store_write_overlap` checks
    `$HOME/.local/share/devcroft-artifacts` (ignoring `XDG_DATA_HOME`);
    however `devcroft policy --render` still exits 0 without refusing the
    overlap.
  - *Project root inside a denied subtree (`$HOME/.ssh/proj` under `/var/tmp`
    so temp redirect does not mask paths):* `up` succeeded (`exit=0`),
    writing `$HOME/.ssh/proj/written` inside `exec` succeeded (`exit=0`),
    and reading sibling `$HOME/.ssh/id_rsa` failed (`Operation not permitted`,
    `exit=1`) — while `why --path <HOME>/.ssh/proj/written --op write`
    reported `DENIED` (`denied by rule baseline`, `exit=0`). Recorded in
    `docs/known-gaps.md` until D3 lands.
- **Task 1.3 (linked worktree `git status`, macOS ARM64 / Seatbelt, `nix` + `git 2.55.0`, under `/var/tmp`):**
  - Without a `[filesystem]` grant for `<main>/.git`: `git status` fails with
    `fatal: not a git repository: (null)` (`exit=128`).
  - With `[filesystem] allow = ["."]`, `read = ["<main>/.git"]`: `git status`
    succeeds (`exit=0`).
  - With `[filesystem] allow = [".", "<main>/.git"]`: `git status` succeeds
    (`exit=0`).
  - Note: when `main/.git` lived under `/tmp` (`/private/tmp`), macOS temp
    redirection intercepted ancestor resolution (`fatal: Invalid path
    '/private/tmp/...': No such file or directory`, `exit=128`).
- **Task 1.4 (complete `[filesystem]` inventory across `samples/`, `tests/`, `docs/`):**

| Location | What `[filesystem]` granted | Replacement |
|---|---|---|
| `samples/devbox-citytime-sample/devcroft.toml` (+ `README.md`) | `allow = [".", "/tmp"]` | `nothing` (`.` → `workspace`; `cargo` uses private `TMPDIR`) |
| `samples/flox-clap-sample/devcroft.toml` | `allow = [".", "/tmp"]` | `nothing` (`.` → `workspace`; `TMPDIR` + redirect) |
| `samples/nix-go-sample/devcroft.toml` | `allow = [".", "/tmp"]` | `nothing` (`.` → `workspace`; `go` uses private `TMPDIR` / redirect) |
| `samples/nix-probe-sample/devcroft.toml` | `allow = [".", "/tmp"]` | `nothing` (`.` → `workspace`; `go` uses private `TMPDIR` / redirect) |
| `samples/mise-sample/{,macos-arm64/}devcroft.toml`, `samples/pixi{,-go}-sample/devcroft.toml` | `allow = ["."]` | `nothing` (`.` → `workspace`) |
| `samples/flox-rustup-sample/devcroft.toml`, `samples/nix-flake-sample/devcroft.toml` | Commented `[filesystem]` example | `nothing` (remove comment) |
| `samples/swift-spm-sample/devcroft.toml` | `allow = ["."]` | `nothing` (`research-swift-provider` sample) |
| `tests/config_warnings_cli.rs` | `allow = ["~/.ssh", "~/.aws"]`, `allow = ["~/.ssh"]` | Replaced by D5 refusal tests (unconditional baseline denials remove `Warning::SensitivePath`) |
| `tests/data_dir_grant_cli.rs` | `allow = [".", "~/.local/share/devcroft"]` | Replaced by D3/D5 refusal (or removed) |
| `tests/symlink_escape_cli.rs` | `allow = [".", "escape-link"]` | Replaced by D5 refusal / removed (`SymlinkEscapesProjectRoot` deleted per D9) |
| `tests/tmp_grant_ordering.rs` | `allow = [".", "/tmp"]` and `read = ["/tmp"]` | Keep project-under-`/tmp` baseline ordering coverage without `[filesystem]` |
| `tests/{cli_lifecycle_and_policy,devbox_provider_e2e,macos_exec_redirect,macos_local_temp,mise_provider_e2e,pixi_provider_e2e,provider_addition_is_inert,provisioning_attribution,runtime_namespace,sandbox_attention}.rs` | `allow = ["."]`, `allow = [".", "/tmp"]`, `read = ["/opt/shared"]`, `read = [...]`, golden manifests | `nothing` (`.` → `workspace`; historical `manifest:filesystem.*` origin tests become artifact-deserialization tests; `policy_without_devenv` goldens drop `[filesystem]` and expect `workspace`) |
| `tests/fleet_{commands,init,project,supervisor}.rs`, `tests/mount_locked_flags.rs`, `tests/up_pid_namespace.rs`, `tests/unix_socket_not_mediated.rs` | `read = ["/proc"]`, `allow = ["."]`, `read = [dir]`, `read = ["/etc/hosts"]`, `allow/read` negative controls | `nothing` where redundant (`.` → `workspace`); `read = ["/proc"]` / `read = [host path]` removed (Linux mount view / D5 refusal; check `fleet_project` D5 test updates) |
| `README.md`, `docs/{base-runtime,comparison,decisions,invariants,known-gaps,ssh-validation}.md` | Example `[filesystem] read = ["/opt/reference-data"]`, `~/.zed_server`, `/tmp`, `~/.config/example`, `/proc`, host-bin refusals | Replace with `workspace` framing, versioned-input rule (D5), D10 worktree note, D11/D12; close obsolete macOS `~` and nonexistent-path gaps |

- **Task 5.1 pre-removal `/tmp` sample check (macOS ARM64 / Seatbelt):**
  - `devbox-citytime-sample` (`rm -rf target && cargo build && ./target/debug/citytime version`): succeeded both with `allow = [".", "/tmp"]` (`exit=0`) and with `allow = ["."]` (`0.91s`, printed `0.1.0`, `exit=0`).
  - `nix-probe-sample` (`go build -a -o /dev/null .` and `go run .`): succeeded both with `/tmp` (`exit=0`) and without `/tmp` (`exit=0`); inside the sandbox without `/tmp`, writing `/tmp/devcroft-m51-lit` succeeded in private redirected temp (`exit=0`) and left no file on host `/tmp`.
  - `flox-clap-sample` and `nix-go-sample`: in isolated offline copies, `flox`'s `on-activate` hook (`cargo fetch`) failed at `up` (`status 101`, `Could not resolve host: index.crates.io`, empty `[provisioning.network]`) and `nix-go-sample`'s `go build` failed in session trying to reach `proxy.golang.org` (needs prior host-side `go mod download` from `flake.nix` `shellHook`); neither reached a `/tmp` failure. Linux not measured on this host.

**`remove-manifest-filesystem` implementation & verification (2026-12-06, macOS ARM64 / Seatbelt).**
Implemented groups 2–5 across `src/` (`config`, `policy`, `trust_store`, `lifecycle`, `fleet`, `agent_hook`, CLI), `Cargo.toml` (`pem`, `x509-parser` — already locked in `Cargo.lock`, regenerated `THIRD-PARTY-LICENSES.md`), all 11 sample manifests + `samples/devbox-citytime-sample/README.md`, 22 existing test files + goldens, `tests/remove_manifest_filesystem.rs`, and `README.md`/`AGENTS.md`/`openspec/config.yaml`/`docs/`.

- **Static & doc checks (sandboxed, macOS ARM64):** `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings`, `cargo clippy --locked --all-targets --features test-support -- -D warnings`, `RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps`, and `cargo test --locked --test cli_help_and_version` (`5 passed`). `openspec validate --type change --strict` passed on `remove-manifest-filesystem` and all 11 Group 6 amended changes.
- **Unit & integration verification (macOS ARM64 / Seatbelt, host `BypassSandbox` run):**
  - `cargo test --locked --lib`: `515 passed; 0 failed`.
  - `DEVCROFT_TEST_PROVIDER=nix cargo test --locked --test process_tier_landlock_boundaries -- --nocapture`: `3 passed; 0 failed` (`nix` closure row).
  - Targeted post-fix re-runs: `cli_lifecycle_and_policy` (`10 passed`, `nix` row), `config_warnings_cli` (`4 passed`), `filesystem_deny_never_compiles` (`1 passed`), `provider_addition_is_inert` (`1 passed`), `provisioning_attribution` (`4 passed`), `pixi_provider_e2e` (`6 passed`), `remove_manifest_filesystem` (`8 passed`, including D3, D6, D7, D11, D12, and Seatbelt write/read boundary controls).
  - Full `--no-fail-fast` sweep with `DEVCROFT_TEST_PROVIDER=test`: ~60 integration targets passed (`nix`, `devbox`, `devenv`, `mise`, `test` rows); the 5 migrated assertion failures (`config_warnings_cli`, `filesystem_deny_never_compiles`, `provider_addition_is_inert`, `provisioning_attribution`, `pixi_provider_e2e`) were fixed and re-verified green above. One unrelated failure remained: `tests/broker_claude.rs` (`claude-code-2.1.293` / Bun v1.4.3 macOS arm64 exited with `TypeError: Failed to format a number` inside Bun's bundle before making an HTTP request; `provider_addition_is_inert` confirms baseline Seatbelt grants did not change).
  - **Material skips on macOS ARM64:** Linux mount/PID/user/network namespace & Landlock tests (`mount_locked_flags`, `mount_view_e2e`, `up_pid_namespace`, `runtime_namespace`, `isolated_egress_e2e`, `network_isolation_e2e`, `abstract_socket_not_reachable`, `fleet_*`), `postgres` (`shmget` unsupported under Seatbelt), `rsync` (`chdir` refused under Seatbelt), unauthenticated `flox` FloxHub tests under `DEVCROFT_TEST_PROVIDER=test`, `DEVCROFT_TEST_NODE` JS test, and `script` PTY test.
  - **Linux pending:** tasks `1.1`–`1.3`, `2.4` (live `fleet` CLI), `3.3`/`3.10`/`7.2` (Landlock), `3.6` (fleet mount view), `3.7` (curl/git/Go/Node TLS matrix), and `5.1` (Linux sample `/tmp` checks + online `flox-clap`/`nix-go`).

**Session streams had one bound in each direction missing (2026-11-20).**
The microVM evaluation's unread-output probe found that the keeper queued
a session's output without limit. A client that kept its connection open
without reading grew the keeper by everything the child wrote, and that is
the process tier's keeper too. The channel is now 32 frames (256 KiB).

The opposite direction had two defects:

- **The client queued stdin without limit.** `yes | devcroft exec sleep
  100` took 5.8 GB into the client in 2 s (measured, `tests/exec_stdin_backpressure.rs`
  on the previous code).
- **The keeper wrote stdin to the child inline.** Once a child that does
  not read had a full pipe, the session loop stopped reading the
  connection. Ctrl-C sat unread behind the stdin, and a client that gave up
  left the child running and holding one of the keeper's 16 connection
  slots.

The fixes:

- The client's queue is now bounded at 64 frames, and signals and resizes
  never block on it. A signal that cannot be queued is undeliverable in
  order, so it ends the session the way TERM already did: after the grace
  period, the client closes the connection.
- The keeper writes stdin from its own thread through a 16-frame queue. A
  full queue stops reading the connection, which is the backpressure, but
  the keeper still polls it for hang-up.

Two macOS facts shaped the fix, both measured:

- `poll` reports `POLLHUP` on a unix socket with unread data only when
  `POLLIN` is requested; with `events = 0` it reports nothing.
- `send(…, MSG_DONTWAIT)` blocks on a blocking `AF_UNIX` socket. That one
  also broke the first version of the libkrun vsock patch.

An ordered stream cannot do better than this. A signal behind unconsumed
stdin is delivered only once the child reads, or the session ends.

The SSH server had the same inline stdin write, with a worse reach: it ran
in a tokio handler on a two-worker runtime. A blocked worker also stopped the
runtime's timers, so the first test of the fix passed for the wrong reason.
Its `tokio::time::timeout` froze along with the stall and reported a 26 ms
reply that had in fact waited 5 s. The tests now measure wall-clock time.

A queue in front of the child could not fix this alone. russh 0.62.5
returns window credit on receipt, so past any bound the choice was between
memory and stalling the connection. The fix is the consumed-input windows
already qualified in `experiments/microvm`, now in production through
`vendor/russh` (`devcroft-russh`). A `[patch.crates-io]` override was
tried on paper and measured on a probe crate: `cargo package` drops it, so
the published binary would have used unpatched russh without any error.

**`add-not-applicable-status` implementation (2026-12-08, macOS ARM64).**
Added `Status::NotApplicable` (`"not-applicable"`) to the closed capability
vocabulary in `src/backend_capabilities.rs`, updated `doctor_backend_capabilities()`
in `src/bin/devcroft.rs`, moved `abstract-unix-sockets` on macOS from `unverified`
to `not-applicable` (citing both independent `aarch64-darwin` probes: Python
`bind("\0devcroft-probe")` -> `ENOENT` and C `sockaddr_un` with explicit `addrlen`
-> `ENOENT`), kept Linux rows and macOS `per-agent-network-namespace` (`unsupported`)
unchanged, and recorded the measurement in `docs/known-gaps.md`. `devcroft doctor`
on macOS ARM64 now reports `not-applicable on this platform` for `abstract-unix-sockets`
with zero `unverified` capability entries; Linux verification (`task 5.5`) remains pending.

**Every Linux materialization was refused for its own CA bundle (2026-12-11).**
`remove-manifest-filesystem` D12 made the installer's TLS roots a rebuilt
bundle that devcroft owns (`src/lifecycle/materialize.rs`, Linux only, for
installers such as pixi that load the system roots). It wrote that bundle
into the sandbox's state directory, which sits under devcroft's
baseline-denied data directory. The deny-overlap check then refused the
materialization policy before the installer started:
`'~/.local/share/devcroft' is denied but overlaps grant
'…/.local/share/devcroft/<name>/ca-bundle-*.pem'`. This was measured with mise
on Linux aarch64 (Landlock ABI 10) while trying to set up an `fx` project.
macOS never builds this bundle, so the macOS runs of D12 could not show it.
The bundle now goes to the sandbox's artifact directory, where `up` already
writes the session's bundle, so an installer and a session use the same
file. `.gitignore` is written there first, because this can be the first
write into the project. The test
`the_installers_ca_bundle_is_granted_from_the_artifact_directory_not_the_state_directory`
compiles the real materialization policy with the bundle in each location.
It runs on both OSes, because the check isn't platform-specific. The fix
hasn't been re-run on Linux with mise or pixi yet.

**A failed brew install poisoned every retry of the same formula (2026-12-11).**
`add-brew-package-layer` task 5.4 rolls back a failed install: it unlinks the
plan's kegs, removes their records and deletes their directories. With the
signer seam (`test-support`) set to `noop`, the install failed as designed,
rolled back, and left `brew list` empty. A retry without the seam then
failed with the same error: `libonig.5.dylib: 1 code page hash(es) do not
match the file`. zerobrew relocates and signs a bottle once, when it
publishes the bottle's store entry (`.zerobrew/store/<sha256>`). A later
install clones that entry as it is, so the entry the broken signer left
behind was reused. The rollback now also runs zerobrew's `gc` and deletes
the plan's store entries. It needs both because `gc` only sees recorded
entries, and an entry published before `execute` failed was never recorded.
It keeps the downloaded blobs, which zerobrew checks against their sha256
when it reuses them. `tests/brew_signer_and_rollback.rs` asserts that the
store is empty after each failure and that the retry runs `jq`. That test
needs `research-brew` and `test-support`, so default CI doesn't compile it.
It ran on macOS 15.8.3 arm64 with the `test` row.

**The zerobrew signer spike (2026-12-11, macOS 15.8.3 arm64).**
`spikes/zerobrew-signer` linked zerobrew at `52094783` and put only its own
applets on the installer's `PATH`. Four findings shaped
`add-brew-package-layer`:

- **zerobrew's warnings are invisible.** With a signer that failed, signed
  nothing or was missing, zerobrew reported `installed=2` and no error.
  It logs a failed `codesign` with `warn!`, and without a `tracing`
  subscriber that reaches no one. The kernel then killed the binaries
  (exit 137). Only the driver's own check after `execute` caught all three
  files. That check is now the applet's verification (D5), and it never
  runs the binaries it checks.
- **A link isn't a grant.** A link from `/opt/zb/<id>` into the workspace
  doesn't make the prefix usable. Seatbelt refuses both the exec and the
  dyld load through the link, so the prefix gets its own grant
  (`brew:prefix`).
- **An in-place overwrite kills.** A Mach-O rewritten in place after it has
  run is killed by the kernel on its next run. The signer writes a copy and
  renames it over the original.
- **The host's `liblzma` is refused.** A build that linked the host
  Homebrew's `liblzma` couldn't start inside a sandbox, which is correct.
  `xz2` is linked statically.

**What a 57-formula sample found in the brew applet (2026-12-11).**
`add-brew-package-layer` tasks 6.2 to 6.4, on macOS 15.8.3 arm64. Five
defects, all fixed. The first run of the sample installed 51 of 57.

- **Every install reinstalled.** zerobrew's plan includes kegs that are
  already installed, and `execute` records them again. The applet's
  "already installed" branch never ran. Two sessions installing the same
  formula both reported "installed". The applet now drops installed kegs
  from the plan while it holds the lock.
- **`chmod` wasn't on the private `PATH`.** zerobrew's `set_permissions`
  post-install step runs `chmod` by name, and the applet's `PATH` is the
  private tools directory only. That failed python@3.13, redis, and nmap
  through python@3.15. The runtime's `chmod` applet is now linked there.
- **Object files were treated as code.** The check refused ruby's `.o`
  files and go's `.syso` as unsigned. Mach-O object and dSYM files are
  never signed, and they never run. The signer and the check now handle
  only executables, dylibs, bundles and the dynamic linker.
- **Copy and rename broke hard links.** perl's bottle hard-links
  `bin/perl5.44.0` to `bin/perl`. Re-signing one name through a copy gave
  that name a new file and left the other name patched and stale. zerobrew
  then had nothing left to patch under the other name, and never signed
  it. That made the failure depend on order: perl installed in the first
  run and failed in the second. A file with several links is now rewritten
  in place, which is safe because nothing in a fresh store entry has run.
- **Stubs failed silently.** zerobrew captures a tool's output, so a stub's
  message went unseen. Each call is now also appended to
  `.zerobrew/stub-calls.log`. The sample made no such call.

A runtime generation isn't rebuilt while the generation number stays the
same. So after a rebuild, a sandbox kept running the previous binary's
applets until `up --recreate`. The first retry of the five fixes measured
the old binary for that reason.

**An agent object's symlink check compared a canonical path with a raw
one (2026-12-24).** Both the extracted-tree check and the content digest
resolved each symlink with `canonicalize` and then tested the result
against the store root as given. Under a root reached through a symlinked
directory, such as macOS's `/var` → `/private/var` for `TMPDIR`, every link
inside the object looked like an escape. No recipe before `npm-lock`
shipped a symlink, so nothing had hit it. The `.bin` links of the first
`npm-lock` test did. Both checks now compare against the canonical root.
The digest still names entries relative to the root as given, so its
values didn't change.

**A workload could run a hook on the host through flox's derived copy
(2027-01-01).** devcroft activates a hook-free copy of a flox environment on
the host. It kept that copy in the project's `.devcroft/flox-env-<fingerprint>`
and reused it after comparing only the locked packages. A session could write
there. On macOS, a process in the sandbox appended a `[hook]` to the copy's
`manifest.toml`, and the next `up --recreate` ran it outside the sandbox: it
created a file that the same process had been refused. flox then re-locked the
copy and devcroft refused the drift, but only after the hook had run. Only
projects that declare a hook had a copy. The copy is now in devcroft's state
directory, which every sandbox is denied, and the captured environment names
store paths instead of the copy's links. VM mode was never affected, because it
builds its copy in memory. Two related routes were measured with flox 1.14.1
and run nothing on the host: a hook present only in the manifest embedded in
the lock, and `BASH_ENV` set through `[vars]`.
