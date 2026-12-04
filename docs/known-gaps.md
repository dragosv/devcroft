# Known gaps

The long-form detail behind the README's short "Known gaps" list. Each of
these is a gap in what's actually built, not a design decision —
`docs/decisions.md` has the falsifiable "why not X" reasoning for the
latter.

## Every sandbox inherited the operator's shell — fixed

Until `own-sandbox-environment`, **no environment filtering existed at
all.** `up` computed the sandbox's environment carefully — every provider
runs activation under `capture::canonical_base_env()`, `.env_clear()` plus
a real `HOME` and a canonical `PATH`, explicitly so the result depends on
the manifest and lockfile rather than on whoever ran the command — and
then `spawn_keeper` let its `Command` inherit, layering the operator's
shell straight back on top of the result computed without it.

Measured on one host, one project: **180 variables reached a sandbox, 101
byte-identical to the invoking shell**, including live API tokens
belonging to tools with nothing to do with the project. Not a missing
filter — a discarded guarantee.

The sharp edge is that the policy already knew better. The baseline denies
`~/.aws`, `~/.ssh`, `~/.config/gh` and the rest, so a sandbox could not
read the file a credential lives in while holding that same credential in
its own environment. Both halves shipped in the same binary.

Two smaller findings from auditing what devcroft's own internals left
behind, fixed with it:

- `DEVCROFT_SSH_HOST_KEY` was readable inside every sandbox, containing
  `BEGIN OPENSSH PRIVATE KEY`. The keeper needs it — it cannot read keys
  off disk once restricted — but sessions inherit the keeper's
  environment, so the control plane's private key was handed to the
  workload the sandbox exists to confine. `keeper_main` now takes both
  keys out of its own environment in its prologue, before the first
  `thread::spawn`, since `remove_var` is only sound single-threaded.
- `HOME` pointed at the host user's home, which the baseline denies. It is
  now `<project>/.devcroft/<name>/home`, writable, and assigned *after*
  `self_restrict` so the policy's `~/…` denials still resolve against the
  host's home when they are compiled.

**What a user may have to do.** A project relying on a variable that was
arriving by inheritance now needs one line naming it:

```toml
[env]
forward = ["GH_TOKEN"]
```

The failure mode is a tool that worked yesterday not finding a variable,
surfacing inside the sandbox and far from its cause, so
`devcroft why --env GH_TOKEN` answers it directly and prints the line
above when that is the answer.

## Eight Swift sandboxes cost eight builds

**Research builds only.** A standard build has no swift provider and
refuses `provider = "swift"` (`exclude-swift-from-standard-build`); this
entry records the provider behind the `research-swift-provider` feature.

The closure tier's headline property — "eight sandboxes of one project
cost one build, because they share a content-addressed store" — is **false
for `env.provider = "swift"`**.

SwiftPM has no shared store. Each sandbox resolves and builds its own
`.build/checkouts`, so N sandboxes of one Swift project cost N fetches and
N builds. This is criterion 3 of `docs/decisions.md` §1 failing, and it is
the price that entry records the provider paying in exchange for criterion
4 — devcroft never evaluating `Package.swift`.

The cache is now per project rather than per user, which changes where
it lives and not what it costs. Measured: SwiftPM honours
`SWIFTPM_BUILD_DIR` for the scratch directory but **nothing** for the
cache — `strings` over `swift-package` yields no cache equivalent, and
only `--cache-path` works — so the provider writes a `swift` shim that
adds it (see the entry below), and the cache lands at
`.devcroft/swift/cache/swiftpm`. Eight sandboxes are eight caches, as
they were eight before under `~/Library/Caches`; nothing here is shared,
and nothing here is content-addressed.

A measurement hazard worth repeating, because it produces a confident
wrong answer: **macOS resolves the home directory from the password
database, not from `$HOME`**. Pointing `HOME` at an empty directory and
observing that nothing was written there reads as "SwiftPM needs no home
access" and is false — the real cache was written throughout. Compare
mtimes instead.

## Port collisions: fixed on Linux, still real on macOS

**The platform split is stated first because this entry used to bury it.**
The fix is a network namespace, namespaces are Linux-only, and a reader on
a Mac who stopped at the old "Port collisions: fixed" heading got the
opposite of the truth. The macOS caveat was present, forty lines down,
phrased as "a host that cannot create unprivileged network namespaces" —
which never names the platform every Mac user is on.

**On Linux**, `CompiledPolicy::wants_network_isolation` gives a sandbox its
own network namespace when it declares services or `network.ports`.
`devcroft.toml` being committed is no longer a problem: every git worktree
of a repo declares the *same* port, each sandbox has its own port table,
so N of them binding the identical 5432 no longer collide — no allocation,
no cooperation from the service, no config to write. Verified live:
`tests/network_isolation_e2e.rs` brings up two real sandboxes of one
project, has one hold the port open, and confirms the other binds the
identical number anyway.

**On macOS they collide, measured.** Two git worktrees of one repository,
brought up as separate sandboxes with `--name`, both declaring
`ports = [17777]`:

```
wta: python3 hold.py            -> HELD
wtb: python3 probe.py           -> BIND-FAILED errno=48 Address already in use
host: python3 probe.py          -> BIND-FAILED errno=48 Address already in use
```

The host's own `lsof` shows the listener the sandbox created, which is the
same fact from the other side: there is nothing separating the two
sandboxes' loopback, so the second one is refused exactly as any third
process on the machine would be. `up` warns about this every time
(`network isolation is degraded on this host`), and `doctor` reports
`per-agent-network-namespace: unsupported on this platform`.

So on a Mac the answer to "can two worktrees bind the *same* port in
parallel" is **no**. But that is not the question a developer actually
has, and the useful answer is better than it sounds.

### What to do on macOS, measured end to end

**Built in since `add-port-allocation`, for provider-declared services.**
`[network.services.<name>] var = "PORT"` gets devcroft to choose a free port
per sandbox, record it, substitute it into that service's generated config
and into sessions, and report it in `status`. It applies wherever the
loopback is shared, which is every sandbox on macOS. Measured on macOS 15
(arm64) and on Linux under `network.default = "allow"`, which shares the
loopback the same way (`tests/port_allocation_e2e.rs`: the full allocation
cycle, two sandboxes of one repository, and the hardcoded-port refusal; the
two namespace tests are Linux-only). The recipe below is still the answer for
a dev server a session starts by hand, since a session-scoped allocation
(one with no service) is not built.

Two worktrees, **one committed manifest**, both dev servers running at
once. The manifest forwards the variable rather than fixing it:

```toml
[env]
provider = "nix"
forward = ["PORT"]      # value comes from the shell that runs `up`

[network]
default = "deny"
ports = [17777]
```

```sh
# worktree A
devcroft up --name wta            # service takes its own default

# worktree B — same file, different shell
PORT=17778 devcroft up --name wtb
```

Measured on macOS 15, both listening simultaneously:

```
A: LISTENING 17777
B: LISTENING 17778
host lsof: python3 5685 127.0.0.1:17777
           python3 5724 127.0.0.1:17778
```

This works because `[env] forward` reads the invoking shell, and the two
worktrees have different shells even though they share the committed
manifest — which is exactly the asymmetry the collision needs. `--name`
does the same job for the sandbox identity.

**Three honest limits**, because this is coordination, not isolation:

- **The service has to read the variable.** Most dev servers do (`PORT` is
  honoured by Vite, Next, CRA, Rails, `manage.py runserver`); a database
  declared in a flox `[services]` block generally does not, and there the
  answer is still a different port written into that service's own config.
- **Nothing is isolated.** Both ports live in the host's table and are
  visible to the host and to each other. This avoids the collision; it
  does not separate the sandboxes.
- **Only the macOS story needs this.** On Linux both worktrees keep the
  identical port and the namespace separates them, so the recipe above is
  a macOS workaround rather than the general answer.

**Egress works inside that namespace too**, which was not true when this
section was first written. The original scope excluded any sandbox
wanting `network.allow`, on the reasoning that an isolated namespace has
no route to the host-bound egress proxy and closing that needs a
forwarding helper (pasta/slirp4netns) blocked on `/dev/net/tun`. That
reasoning was about *IP routing*, which devcroft never needed — it needs
TCP streams reaching a proxy. A pathname unix socket crosses a network
namespace, so the proxy gained a unix listener and the keeper relays to
it from inside the namespace. `tests/isolated_egress_e2e.rs` asserts both
properties in one sandbox: it binds its declared port while the host
holds the same number, *and* reaches an allowlisted host while a
non-allowlisted one stays refused.

**A granted port is namespace-local, and that is a behaviour change.**
Before isolation, a dev server bound inside a sandbox answered on the
host's own `127.0.0.1:<port>`; now it does not — measured, both
directions. That is the same property that stops two sandboxes colliding,
seen from the other side. `up` prints a note naming
`ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft` when it applies,
`policy --render` marks the ports
namespace-local, and `tests/host_port_reachability.rs` asserts both
directions so a future host-side mapping (fleet's D8) has to update the
claim rather than silently contradict it.

Two further limits worth knowing:

- The relay binds the proxy's own port number inside the namespace, which
  is what keeps `HTTP_PROXY` and the compiled `proxy_only` gate identical
  isolated or not. If a manifest also declares that number in
  `network.ports`, isolation is skipped with a warning rather than
  breaking egress — the proxy port is OS-assigned from the ephemeral
  range, so this is rare rather than theoretical.
- A host that cannot create unprivileged network namespaces — every macOS
  host, and some hardened Linux ones — degrades to the shared host port
  table, with one warning at `up`. See the macOS measurement above.

  **That warning now fires only when the sandbox has something to lose.**
  It used to fire for every deny-network sandbox, which on macOS is every
  sandbox, and its text described a port collision most of them could not
  have — a desktop application declares no services and no ports. Isolation
  is still *requested* for every deny-network sandbox, because Landlock is
  TCP-only and on Linux the namespace is the only thing closing UDP; but on
  macOS that is not a loss. Measured: a full DNS round-trip to 8.8.8.8 from
  inside a sandbox with `network.default = "deny"` fails with
  `Operation not permitted`, while the same probe on the host returns 61
  bytes. Seatbelt's outbound deny covers UDP where Landlock's does not, so a
  macOS sandbox with no ports and no services loses nothing by having no
  namespace, and is no longer told otherwise.

Fleet (`add-linux-agent-fleet`) is a second, harder consumer of the same
primitive — N agents under one supervisor, plus an optional host-side
mapping for reaching one from outside — not yet built.

## UDP was not blocked by `network.default = "deny"` — fixed by isolation

**Landlock's network rules are TCP-only.** `NetPort` gates
`connect`/`bind` for AF_INET *stream* sockets and says nothing about
datagrams, so a sandbox with `network.default = "deny"` and an allowlist
naming one host completed a full DNS round-trip to `8.8.8.8:53` — query
sent, 61 bytes of reply received. The allowlist constrained nothing
because it was never in the path. DNS exfiltration and QUIC/HTTP3 would
both have bypassed the proxy entirely.

nono *does* ship a seccomp filter denying UDP, raw and non-stream sockets.
It is `apply_auto`'s fallback for pre-V4 Landlock kernels and is never
installed on a V6 host — the same trap `add-egress-proxy` task 0 hit with
`install_seccomp_proxy_filter`. Reading the library for "does it deny
UDP" answers yes, about the wrong path.

**Closed** by giving every `network_block` sandbox its own network
namespace, not only those declaring ports. An isolated sandbox has no
route out at all, so UDP fails with `ENETUNREACH` whatever the policy
layer covers. Egress that is wanted still works, through the relay.
Asserted in `tests/udp_egress_denied.rs`, which was verified to fail
(`LEAK 61`) with the fix reverted.

**Residual:** a host that cannot create unprivileged network namespaces
gets no isolation and therefore still leaks UDP. `up` warns about the
missing namespace, but the warning is about port collisions and does not
mention this. Closing that properly needs the seccomp filter nono only
installs on old kernels — an upstream ask, or a devcroft-side filter.

**The same residual has a TCP half, found while re-deriving fleet's D9
(2026-09-26).** `NetPort` scopes by port number, not address. The name
`allow_localhost_port` says "localhost", but the rule it compiles to does
not. Measured with a raw Landlock ruleset granting `ConnectTcp` for one port:
a connect to the container's non-loopback address on that port succeeded,
while other ports got EACCES. On a host without a namespace, then, a
sandbox can reach *any* host on the proxy's port or on any declared
`network.ports` port. The proxy port is OS-assigned and ephemeral, so
reaching it on a remote host requires a listener placed there on purpose,
which is not an accident. Isolated sandboxes are unaffected, since they have
no route to any address but their own.

## Unix sockets are not mediated by Landlock — both halves now closed, on both platforms

**Landlock's network rules cover TCP only.** `connect()` to a pathname
unix socket falls through to ordinary filesystem permissions, so
Landlock alone never mediated it — *including sockets in directories the
compiled policy does not grant*. That was measured, not inferred, by
`tests/unix_socket_not_mediated.rs`, and it is the reason this entry
existed.

**`add-mount-isolation` closes the pathname half.** Every sandbox now
gets its own mount namespace and filesystem view
(`fleet::mount::construct_view`), and a socket outside that view simply
does not resolve — `connect()` fails with `ENOENT`, not a permission
error, because there is no path left to name. Measured, not assumed:
`tests/unix_socket_not_mediated.rs` (same file, inverted) now asserts
the refusal, live, including the instance that mattered most —
`/nix/var/nix/daemon-socket/socket`, `srw-rw-rw-` under nix's multi-user
model, previously reachable with `/nix` ungranted and now not. That was
exactly the package-manager authority `sandbox-provisioning` P2a/P2b
says an agent must not hold; that guarantee is now kernel-enforced
rather than resting on devcroft's own refusal to grant a path.

**The gap had two halves; only the harder one needed new machinery, and
the other turned out to already be closed.** Unix sockets come in two
kinds and Landlock treats them differently:

- **Abstract** sockets (`@`-prefixed, no filesystem path — dbus, X11,
  PipeWire, systemd-journald on a typical desktop) *are* expressible, and
  **this half was already closed, not open** — corrected here after
  `add-backend-capabilities` traced it properly. Landlock V6 has
  `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET`; nono requests it whenever
  `IpcMode::SharedMemoryOnly` is set, and that is nono's own `#[default]`
  — devcroft never calls `set_ipc_mode` at all, so every sandbox already
  gets it, with no code change ever needed. A prior version of this entry
  read "devcroft still does not set it", reasoning from "we never call
  `set_ipc_mode`" without checking what the *unset* default resolves to.
  Measured live, not just traced: a probe (`__abstract_socket_probe`)
  applying devcroft's real, unmodified `CapabilitySet` against a real
  abstract socket gets `EPERM`. Unrelated to the mount view either way —
  a namespace does not change which abstract sockets are visible;
  Landlock's own scope rule is the only lever, and it was already pulled.
  Requires Landlock ABI V6+; older kernels get no enforcement here, which
  `add-backend-capabilities`'s matrix records as the platform boundary
  rather than a gap in what devcroft asks for.
  On macOS (`aarch64-darwin`), `abstract-unix-sockets` moved from `unverified`
  to `not-applicable` (`add-not-applicable-status`): Darwin treats `sun_path`
  as a filesystem pathname and has no abstract namespace. Measured with two
  independent probes so `unverified` wouldn't be replaced by an assumption
  or a C-string binding artefact: Python `bind("\0devcroft-probe")` and C
  `sockaddr_un` with `sun_path[0] == 0` and an explicit `addrlen` both return
  `ENOENT`. Keeping `not-applicable` distinct from `unsupported` avoids
  misrepresenting an absent threat as a platform loss (unlike
  `per-agent-network-namespace`, which remains `unsupported` on macOS).
- **Pathname** sockets (`/nix/var/nix/daemon-socket/socket`) were not
  expressible at any Landlock ABI — the half `add-mount-isolation`
  closes, described above.

**How it was closed, for the record.** Not a Landlock rule (none exists
for AF_UNIX) and not seccomp filtering on `connect()` — a mount
namespace, per sandbox, whose view is narrow enough to remove the socket
and wide enough that a real compile still works
(`/nix/store` read-only, `/nix/var` absent; measured across flox, nix,
and devbox, zero `/nix/var` accesses in any real build). Seccomp on
`connect()` remains a live idea for `add-egress-proxy`'s D9
proxy-only path, independent of this.

**The same property is load-bearing in the other direction**, which is
why it was worth closing this way rather than only patching the one
instance: a pathname unix socket crosses a *network namespace* too. That
is what lets a network-isolated sandbox reach devcroft's host-side
egress proxy without a TUN device or a forwarding helper — and it is
exactly why the mount view has to name that one socket back in
explicitly (design.md M3) rather than only ever removing paths.

### macOS closes the same gap on the other axis (`add-macos-unix-socket-scoping`)

Everything above is Linux. macOS has no user/mount namespace, so for a
while this entry recorded the pathname half as closed on Linux and simply
open on macOS. **It is now closed there too, and it needed no new
mechanism — only a measurement.**

Seatbelt classifies a unix-socket `connect()` as `network-outbound`, not
as filesystem access. So the `(deny network*)` rule devcroft *already*
compiles for `network.default = "deny"` covers AF_UNIX, and always did.
Measured live on macOS 15.7.4 (arm64) against this host's real
`nix-daemon` socket, the same instance that mattered on Linux:

- Network unrestricted: the sandbox connects to the daemon socket **even
  though `stat()` on the same path is denied**. `connect()` is not gated
  by the filesystem layer at all — that is the gap, reproduced.
- `network.default = "deny"`: the same connect is refused `EPERM`, with
  no devcroft code change. The mechanism was shipping; nobody had checked
  it, so nothing claimed it.
- Reachable again only via an explicit `nono::UnixSocketCapability` grant
  for that exact path, which is what keeps a sandbox's own egress
  reachable and admits no other socket.

Asserted in `tests/unix_socket_not_mediated.rs`'s macOS half, which is
split from the Linux half deliberately: the two platforms produce
different failure shapes (`EPERM` from a rule, versus `ENOENT` from a
path that no longer exists), and one shared assertion would be vacuous on
whichever platform it was not written for.

**Three residual limits, all narrower than the gap was but none of them
nothing:**

- **It is scoped to deny-default sandboxes.** An `allow`-default macOS
  sandbox still reaches any world-accessible unix socket, where an
  `allow`-default *Linux* sandbox does not — a mount view removes the path
  regardless of network mode. Same manifest, weaker guarantee on macOS.
- **Reachability only, not visibility.** macOS gets no filesystem view, so
  nothing narrows what a sandbox can *see*; only what it can dial. The
  broader `add-mount-isolation` claim stays Linux-only, honestly.
- **A manifest grant does not open a socket on macOS, even conceptually.**
  Filesystem and unix-socket grants are orthogonal layers in the backend
  library (`[filesystem]` itself was removed in `remove-manifest-filesystem`,
  and nothing in `devcroft.toml` can open an arbitrary unix socket beyond
  `[ssh] forward_agent` for `SSH_AUTH_SOCK` and the sandbox's own egress
  proxy socket).

`devcroft doctor` reports this as `pathname-unix-sockets:
enforced (degraded)` on macOS, with both degradations named in the entry
itself rather than in a footnote.

## Host binaries execute on macOS, even at ungranted paths — fixed

**`own-policy-baseline`'s "the host toolchain is denied" property was
Linux-only, and nothing said so until this entry was written.** It was
measured on Linux, where Landlock's default-deny filesystem policy covers
execution like any other access. macOS does not work that way: the backend
library's Seatbelt profile carries an unconditional `(allow process-exec*)`,
and Seatbelt treats executing a file as a separate operation from reading it.

Measured live in a real devcroft sandbox on macOS 15.7.4, with a devbox closure
and `network.default = "deny"`:

- `/bin/echo`, `/bin/ls`, `/usr/bin/gcc` and `/usr/bin/clang` all **executed**,
  none of them granted by the manifest, the provider, or the baseline.
- Reading those same paths was **refused**: `ls -l /usr/bin/gcc` from inside the
  same sandbox got `Operation not permitted`, as did `cat /etc/hosts`,
  `ls ~/.ssh`, and `ls /usr/bin`.

So the filesystem boundary was real; it simply did not extend to `execve`. A
host binary that ran still could not *read* anything the policy denied, so it
could not exfiltrate project files it was not already granted — but "the
sandbox runs only what the closure provides" was not true on macOS, and a
build that silently picked up a host tool succeeded there and failed on Linux.

**Fixed, in devcroft, through a seam the library already had.** The previous
version of this entry said the fix was upstream-only, because the profile is
the library's to generate. That was wrong: `CapabilitySet::platform_rule`
injects raw Seatbelt rules, and the library emits them **after** everything it
generates itself — deliberately, so that a targeted deny wins under
Seatbelt's last-rule-wins evaluation (its own comment cites nono #970). So
`policy::capability_set::scope_exec_to_read_grants` appends
`(deny process-exec*)` and then one `(allow process-exec* (subpath|literal
...))` per read grant, in both spellings the library emits for `file-read*`.
That is exactly Landlock's semantics — the library maps a read grant to
`ReadFile | ReadDir | Execute` there and nothing else carries `Execute` — so
the two platforms now agree.

Three measurements, in the order they were needed:

| probe | result |
|---|---|
| a second `sandbox_init()` from an already sandboxed process | `EPERM`, either order — Seatbelt does not stack, so no macOS analogue of the library's Linux-only `restrict_execute` layer is possible; the rule has to be in the one profile |
| `(deny default)` + scoped `process-exec*` on a granted dir | a copy of `/usr/bin/true` there runs; `/bin/sh` refused at `execve` with `EPERM`; the same grants without the rules run `/bin/sh` |
| `tests/devbox_provider_e2e.rs`, host-gcc assertion un-gated on macOS | passes with the rules; **fails without them** (`gcc --version` printed a version) — the control that shows the rules are what does it |

`policy --render` states the rule as `process.exec: filesystem.allow +
filesystem.read only   baseline`, on both platforms, and `doctor` carries it
as `execute-scoping`. A typed mode in the library — so a consumer does not
have to know the last-rule-wins detail — is proposed in
[nono-process-exec-issue.md](nono-process-exec-issue.md), with an
implementation; until it lands, the raw rules are the fix, and they are
derived from `caps.fs_capabilities()` so they cannot drift from what
Seatbelt was actually granted.

**Landed upstream in nono 0.82.0** (pinned 2026-11-15): the library now
scopes `process-exec*` to its read grants itself. devcroft's rules are kept,
redundant but harmless, until a macOS run of `tests/devbox_provider_e2e.rs`
shows the host-gcc assertion still passing without them. Not yet measured
on macOS.

## A C toolchain from a closure cannot link on macOS

Related to the above but a separate cause, and it makes the devbox/nix closure
tier genuinely less useful on macOS rather than merely less strict.

A C compile from a nix closure fails **at link**, not at compile: the
`cctools-binutils-darwin` linker wrapper drives `ld` through a shell process
substitution and reads `/dev/fd/63`, which devcroft's macOS baseline does not
grant. The baseline grants `/dev/ptmx`, `/dev/null` and `/dev/urandom` and
nothing else under `/dev`, so the read is refused and the build stops with
`collect2: error: ld returned 1 exit status`.

Granting `/dev/fd` would fix it, and that is a real baseline widening rather than
an oversight to patch quietly — `/dev/fd` exposes every file descriptor the
process holds, which is exactly the kind of grant `own-policy-baseline` exists to
make deliberately and with a measurement behind it. Left to that change.

Found while making the test suite run on macOS for the first time
(`add-macos-unix-socket-scoping`); the Linux half of the same test is unchanged
and still asserts the full compile-link-run path.

## On macOS, absolute paths are redirected, and some programs lose the redirect

Inside a macOS sandbox the host's `/bin` and `/usr/bin` are refused, and there
is no per-sandbox view to put anything else there. devcroft instead loads a
small library into every process it starts in the sandbox, which redirects an
exec of a base name's absolute path (`/bin/sh`, `/usr/bin/env`, `/bin/ls`) to
the file that name resolves to on the sandbox's `PATH`. `#!` scripts,
`system()` and `popen()` follow. `devcroft policy --render` lists where each
resolves ([base-runtime.md](base-runtime.md)). A native-mode sandbox, which
only a research build's swift provider makes, runs the host's files and has
no redirect.

The redirect is compatibility, not a boundary: where it is lost, the policy
decides, so the exec fails with `EPERM`. That holds for every provider in a
standard build: flox, mise and pixi measured 2026-11-27. Measured
2026-11-23, macOS 15.8.3 arm64, unless noted:

| What loses it | Example |
|---|---|
| Apple-signed programs | `/usr/bin/make` drops it outside a sandbox and does not start inside one (2026-11-22) |
| Hardened-runtime programs without the entitlements that allow it | mise's official `go1.24.0.darwin-arm64`. For a Go from mise devcroft adds an `-exec` to `GOFLAGS`, so programs `go run` and `go test` start have it again (2026-11-24). What `go generate` starts does not: a `#!/bin/sh` script there is `EPERM`, and `sh ./script` works. Node's official 26.4.0 is hardened but carries the entitlements, and keeps it |
| A cleared environment | GNU `env -i /bin/sh` fails with `EPERM`. devcroft's own `env -i` keeps the redirect |

A hardened agent loses it for everything it starts, too. Measured 2026-12-13,
macOS 15.8.3 arm64, outside a sandbox, with Claude Code 2.1.332 as
`downloads.claude.ai` publishes it (SHA-256 `5b8214f8…700f`; hardened,
team `Q6L2SF6YDW`, without `allow-dyld-environment-variables`) and a probe
library in `DYLD_INSERT_LIBRARIES`:

| | Library in the agent | A child it starts directly sees `DYLD_INSERT_LIBRARIES` | Library in that child |
|---|---|---|---|
| As published | no | no | no |
| Re-signed ad-hoc, without the hardened runtime | yes | yes | yes |

The child was an MCP stdio server that `claude mcp list` spawns without a
shell. The agent's JavaScript is the same in both copies, so dyld removed
`DYLD_*` from the published binary's own environment. That's inferred: the
binary ignores `BUN_BE_BUN=1`, so its environment couldn't be printed. The
re-signed copy, run with `-p` and a dummy key against a local server that
answers 401, started, loaded the library, sent `POST /v1/messages` and
stopped at `Invalid API key`. It doesn't check its own signature or team, and
a prompt needs neither `automation.apple-events` nor `device.audio-input`.
`add-agent-adhoc-resign` re-signs such an agent after its published digest
verifies. A recipe artifact declares it with `macos_signature = "adhoc"`;
`agent list` marks the recipe, and `up`, `agent install` and `agent run`
print one line saying so. For an embedded recipe, `up` and `agent run` also
refuse an object whose digest isn't the one its qualification row measured. In a
sandbox (2026-12-13, `agent run`), a literal `/bin/sh -c` that Claude Code
starts directly ran the sandbox's shell when re-signed, and failed with
`EPERM` on the vendor's signature ([agents.md](agents.md)). Three
consequences:

- The agent no longer carries its vendor's team. Observed: in the sandbox,
  Claude Code 2.1.332 looks its login up through
  `/bin/sh -c security find-generic-password … "Claude Code-credentials"`,
  and `security` isn't in the sandbox, so the lookup fails before any
  Keychain call. Inferred, not measured: a Keychain item the vendor's binary
  created on the host is keyed to that team, so it wouldn't match the
  re-signed agent if it asked directly, and whether macOS would then show a
  prompt is unknown. Sign in inside the sandbox, or use the broker.
- An agent that checks its own signature or team at start can't declare the
  field: its recipe's measurement runs it, and a refusal there keeps the field
  out. Claude Code 2.1.332 doesn't check.
- The hardened runtime's protections inside the agent process are gone
  ([threat-model.md](threat-model.md)): protection against code injection by
  the same user's processes, and library validation where the vendor binary
  still had it (Claude Code 2.1.332 carried `disable-library-validation`
  already). On macOS every sandbox runs as the host user. The policy is
  unchanged.

Without re-signing, Claude Code can put the library back for what it starts.
Measured 2026-12-18, macOS 27.3 arm64, Seatbelt, a `test-support` build, with
Claude Code 2.1.346 on the vendor's signature (a user recipe without
`macos_signature`) through `agent run` against `fake-llm`. Its Bash tool ran
a literal `/bin/sh -c`, a write to `/tmp`, and a `#!/bin/sh` script:

| Variables the recipe set | Bash tool: all three | A `/bin/sh` MCP server it starts |
|---|---|---|
| `CLAUDE_CODE_SHELL` only | `EPERM` | `EPERM` |
| plus `CLAUDE_CODE_SHELL_PREFIX` | ran through the namespace | ran through the namespace |
| plus `DEVCROFT_REDIRECT_RESTORE` | ran through the namespace | `EPERM` |

- **The shell.** Without `CLAUDE_CODE_SHELL`, each Bash call failed with
  `No suitable shell found`. A session's runtime has `sh` but no link named
  `bash`, and this Claude Code accepts only a `bash` or `zsh`. The run named
  a `bash` link to the runtime's `sh` that it created in the project.
- **The prefix.** Claude Code started its Bash commands and its stdio MCP
  servers as `<prefix> '<command line>'`, the whole line in one argument.
  The prefix was a script under the runtime's `sh` that set
  `DYLD_INSERT_LIBRARIES` to the session's library and ran the line with
  `$SHELL -c`. `run/exec.log` recorded the redirected `/bin/sh`.
- **Restore alone.** The runtime's shell put the library back
  (`redirect::restore`), so what the Bash tool started was redirected. An
  MCP server that Claude Code starts directly isn't started by that shell,
  and `CLAUDE_CODE_SHELL_MCP_SERVERS=1` didn't change it.

The prefix ran for the MCP server and the Bash call, and nothing else.
Not measured: hooks, and whether 2.1.346 makes the `security` lookup that
2.1.332 makes at start.

Re-signing doesn't give Claude Code a shell either. Measured 2026-12-19 on
the same host and build with the pinned 2.1.332: in a project with no `bash`,
every Bash call failed with `No suitable shell found`, re-signed or not.
Re-signed, it tried `/bin/zsh --version` and `/bin/bash --version` first. With
a `bash` on the environment's `PATH`, or `CLAUDE_CODE_SHELL` naming one, the
Bash tool ran. Those `bash` files were devcroft's own shell under that name.
So the `claude-code` recipe needs a `bash` on macOS (`add-agent-bash-shell`).
`up` gives the agent the environment's, or the one in the closure that the
session's shell came from. Without either, it refuses the agent and names the
missing `bash`: add it (pixi: `pixi add bash`), or pass `--no-agent`. The limits:

- A mise project has no measured way to add `bash`, so it can't use the recipe
  on macOS.
- An environment with `zsh` and no `bash` is refused. Claude Code accepts a
  `zsh`, but that wasn't measured.
- devcroft's own shell isn't offered, because it reports some failures as
  successes ([decisions.md](decisions.md#rejected-devcrofts-shell-as-an-agents-bash)).
- nixpkgs' bash prints `/etc/bashrc: Operation not permitted` on every command
  Claude Code runs. The command still runs, with its own exit status.
- Measured 2026-12-19 on macOS 27.3 with pixi's `bash` and with a flox closure's.
  Linux isn't measured.

Two further limits:

- Names that are not base names are never redirected: `/usr/bin/make` and
  `/usr/bin/python3` stay refused, and so does a base name that neither the
  environment nor the runtime supplies (`/usr/bin/awk` in a minimal flox
  sandbox).
- The library is a file under `.devcroft/<name>/redirect/`. A sandbox cannot
  write it (`filesystem.write_deny` in `policy --render`); removed from the
  host, dyld aborts processes that try to load it (exit 134, measured outside
  a sandbox), so new sessions are expected to fail until the next `up`. The
  keeper itself never loads it.

A Node single executable application can't take the library at all.
Measured 2026-12-14, macOS 15.8.3 arm64: GitHub Copilot CLI 1.0.125, a Node
SEA, aborts at start in `node::sea::FindSingleExecutableResource` with
`Assertion failed: (magic) == (kMagic)` once a library inserted through
`DYLD_INSERT_LIBRARIES` actually loads. That happens when it's re-signed
ad-hoc, outside a sandbox too. Without the variable, the same re-signed
binary starts. On the vendor's signature, dyld drops the library before it
loads, and the binary starts with the variable set. npm's
`@github/copilot` is only a loader that spawns the same binary from
`@github/copilot-darwin-arm64` (byte-identical, SHA-256 `f29c77ca…`), so
installing it from npm changes nothing. So the `copilot` recipe keeps the
vendor's signature. dyld
drops the redirect from it, the agent starts, and what it starts
directly by a literal `/bin/sh` or `#!/usr/bin/env` is refused by the policy.
That last part is inferred from Claude Code's measurement and wasn't measured
for Copilot. Inferred, not verified in Node's source: Node finds the SEA blob
with `getsectdata` plus the slide of image 0, which isn't the main
executable once a library is inserted.

## Some agents can't be brokered through a path-prefixed endpoint

A broker is reached at `http://127.0.0.1:<port>/broker<n>`, and the agent
sends its API requests under that path. Measured 2026-12-14 on macOS 15.8.3
arm64 with dummy keys, through `agent run`:

| Agent | What happens |
|---|---|
| Amp 0.0.1797177637-gd129ff | It resolves API paths against `AMP_URL`'s origin and drops `/broker0`: it requests `/api/internal?loadPlugins` on the proxy, no route matches, and the connection is reset (`ECONNRESET`). The proxy logs nothing for it |
| Copilot CLI 1.0.125 | `COPILOT_API_URL` moves some of its `api.github.com` traffic to `broker0`, and the rest opens a direct `CONNECT api.github.com:443`, which the proxy refuses (`CONNECT bypasses L7 filtering`) |
| Codex 0.177.4 | With `-c openai_base_url=…`, its Responses WebSocket upgrade is refused (`reason=websocket`) and it falls back to HTTPS on the broker, which works. The embedded recipe selects a provider with `supports_websockets = false`, which makes no attempt (measured 2026-12-22) |

Neither Amp nor Copilot reaches its model through the broker, so both
recipes' `broker-route` probe is `fail` and `up` refuses them
(`agents/qualification-record.toml`). A refused request is never sent
upstream with the real key: the sandbox holds only the placeholder.

## Claude Code's first interactive start failed behind the broker — fixed

Measured 2026-12-21 on macOS 27.3 arm64, through `agent run` with a user
copy of the `claude-code` 2.1.332 recipe and an API key brokered for
`api.anthropic.com`. In a sandbox whose `HOME` had no `.claude.json`, the
interactive TUI exited with code 1 before its first prompt:

```text
Unable to connect to Anthropic services
Failed to connect to api.anthropic.com: ERR_PROXY_TUNNEL
```

On its first start, Claude Code checks `api.anthropic.com` with a direct
`CONNECT`, not through `ANTHROPIC_BASE_URL`. A brokered host is reachable
only through the broker, so the proxy refuses the tunnel. `claude -p` doesn't
make this check.

With `"hasCompletedOnboarding": true` in `.claude.json` the TUI skips the
check, then asks two questions: whether to trust the project folder, and
whether to use the key in `ANTHROPIC_API_KEY`, which defaults to No and
leaves it "Not logged in". That key is devcroft's placeholder, which changes
each time the proxy starts, so the second question came back after every
`up`.

The recipe now declares both settings (`add-claude-agent-recipe` 1.4).
`[launch.home_json]` sets `hasCompletedOnboarding` where it's absent, and
the broker's `approve_placeholder` makes `up` record the current
placeholder's last 20 characters as approved. Measured the same day from a
fresh sandbox: the TUI asked only about the folder and finished a turn through
the broker, and after `down` and `up` it asked nothing and finished another.

Limits:
- The folder-trust question stays the user's.
- `up` writes these settings host-side through the safe update contract.
  If `.claude.json` is a link, isn't a regular file or isn't valid JSON, `up`
  leaves it alone and prints one warning, and Claude asks its questions
  again.
- Seeding the onboarding stops only the first-start check. Every turn, the
  CLI and the TUI also opened direct `CONNECT`s to `api.anthropic.com`, and
  the TUI one to `raw.githubusercontent.com`; the proxy refused them, and
  each turn still finished. The recipe sets
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = "1"`, after which the proxy
  refused nothing (measured 2026-12-22, macOS 27.3).
- The macOS 27.3 row qualifies the embedded recipe (2026-12-22,
  `docs/agents.md`), so this applies to it as well as to a user copy.

## `#!/usr/bin/env` on Linux where the closure has no `env` — fixed

An environment without coreutils used to have no `/usr/bin/env`, so every
`#!/usr/bin/env <interpreter>` script failed with `ENOENT` (measured
2026-11-22, flox). Every view, fleet agents' included, now holds each base
name at `/bin` and `/usr/bin`, linked to what the name resolves to on `PATH`:
the environment's file, or devcroft's runtime (`add-own-userland` 4.2;
measured 2026-11-23 on Linux aarch64, `tests/runtime_namespace.rs`).

What is left: a manifest that grants a directory holding those places
(`/usr`, `/usr/bin`) gets the host's directory there. devcroft adds no link
inside it, absolute paths in it run the host's files, and `up` reports them
`host:`.

## On Linux, data that names your user was made before the sandbox had its own

A sandbox recreated with this version runs as `devcroft`, not as your user
name. Data a service wrote under the old name keeps it: a postgres cluster
initialised before has your name as its role, so a client that does not say
`-U` asks for `devcroft` and is refused. Set `[identity] user` to your own
name, or initialise the data again. Expected from how postgres picks its
default role, not measured.

## macOS keeps the host uid

A process with devcroft's redirect library sees the sandbox's name, home and
shell through the passwd API. On macOS the kernel still uses the invoking
user's uid and gid. Processes without the library use the host's user database.

## devcroft's runtime is uutils, not GNU, and has no `awk`, `diff`, `tar` or `gzip`

Where a sandbox's environment supplies no coreutils (a flox, devenv, mise or
pixi project that does not declare them), its `ls`, `cat`, `env` and the rest
of the 39-name coreutils floor, generation 4's 17-name extension (`expr nproc
base64 od du install paste comm fold dd truncate printenv whoami kill sha256sum
md5sum cksum`), and generation 5's userland families (`grep`, `sed`, `find`,
`xargs` from uutils `uu_grep` 0.2.0, `sed` 0.3.0, `findutils` 0.11.0) come
from devcroft's runtime, linked into the `devcroft` binary
([base-runtime.md](base-runtime.md)). uutils aims at GNU compatibility and does
not reach it on every option, so a script tuned to GNU behaviour can differ
there (see [base-runtime.md](base-runtime.md) for published differences).
`timeout` is excluded because cancelling a waiting shell around it leaves
descendants alive in `timeout`'s separate process group (`docs/decisions.md`).
A project that wants GNU or `timeout` declares `coreutils` (or `gnugrep`,
`gnused`, `findutils`) in its environment, and its executables come first on
`PATH`. nix and devbox sandboxes get GNU from stdenv and never meet the
runtime's versions of those names.

The runtime carries no `awk`, `diff`, `tar` or `gzip`. `diffutils` 0.6.0 was
evaluated and rejected for missing `-r`/`-N`/`-w` and having no library CLI
entry point (`docs/decisions.md`); `awk`, `tar` and `gzip` have no uutils
crate. Those names come from the environment or not at all.

## The runtime's `sh` is brush, and is not a complete POSIX shell

It is `sh` only where an environment has no shell (mise and pixi projects that
install none). Runtime generations 3 through 5 embed `brush-core` 0.6.0 (brush 0.5.0).
Measured on macOS arm64, 2026-12-03, as `sh` through devcroft's multicall,
against `/bin/sh`:

| Behaviour | In the runtime's `sh` |
|---|---|
| `trap 'handler' TERM` | the handler never runs; the signal kills the shell |
| `trap '' TERM`, `trap '' HUP` | not ignored |
| an `EXIT` trap in a subshell | does not run |
| `$!` and `jobs -p` | empty, so a script cannot get a background job's PID, and `wait $!` and `kill $!` do nothing useful |
| `(…) &` and `{ …; } &` | silently lost when the shell exits first: `(sleep 0.2; touch f) & echo d` never writes `f` (0 of 20; `/bin/sh` 20 of 20; 2026-12-19). With a `wait` after it, it finishes |
| `${#s}` | counts bytes, not characters: `ăîș` is 6 (2026-12-19) |
| `wait PID`, `kill PID`, `kill -0 PID` | measured on `brush-core` 0.5.0 with a PID obtained otherwise: `wait PID` returned 99 and `kill PID` was refused (`kill -TERM PID` worked); not remeasured, since 0.6.0 still offers no PID |
| `cmd 2>&1` for an external command | **stderr is not redirected**: it stays on the shell's stderr (observed 2026-11-29 on `brush-core` 0.5.0 natively on macOS and in a VM-mode guest; not remeasured on 0.6.0) |

Generation 3 fixed what generation 2 (`brush-core` 0.5.0, 2026-11-24) got
wrong: an `IFS` that is not whitespace no longer splits literal words or loses
empty fields, `printf` with arguments its format does not use ends, and
`x="export Z=9"; $x` sets `Z`. Linux has not been remeasured on generation 3.

Because `$!` is empty, `cmd & wait $!` returns 0 even when `cmd` fails. A
script that checks its background jobs that way sees a success.

Under the name `bash`, which only a confined installer's scripts reach, also
measured 2026-12-19: `globstar` finds only some files (`w/**/*.rs` matched one of
three), `declare -n` is ignored, and `wait -n` and `printf '%(%Y)T'` fail.

Add a shell to the environment to use that instead (pixi: `pixi add bash`).
`#!/bin/bash` fails where the environment has no bash; nothing else answers
for it. Generation 4's `kill` applet only serves callers that `exec` `kill`
(`xargs kill`, Makefiles, `/bin/kill`, `env kill`); it does not change brush's
`kill` shell builtin, which still shadows it inside `sh` and keeps the
published `kill PID` / `kill -0 PID` behaviour above.

Three things about this measurement are still open (review of 2026-11-25):

- **Only pixi has a qualified route to a real shell** (`pixi add bash`). A mise
  project has no measured equivalent yet, so a mise script that manages
  background processes or traps signals has no demonstrated recovery.
- **The evidence has holes.** `SIGPIPE` is not covered by
  `tests/runtime_shell.rs`, although `embed-brush-runtime` task 1.4 is checked.
- **The startup budget compares against the wrong baseline.** In mise and
  pixi sandboxes, the runtime's shell replaced the host's, not a closure's.
  Against the host's bash it starts about 2.8 times slower on Linux (0.86 ms
  against 0.31 ms, 2026-11-24). The declared budget was checked against a
  closure bash (0.76 ms).

## Interactive pty sessions are refused on macOS — fixed

**`devcroft shell` did not work on macOS, and neither did an SSH session that
asked for a pty.** Both failed with `keeper refused to spawn: Operation not
permitted`. Non-pty sessions (`devcroft exec`) were unaffected.

The cause, measured from inside a real sandbox rather than inferred from the
symptom: `openpty()` allocates a master and then `open()`s the corresponding
**slave** (`/dev/ttysNNN`). The compiled profile grants the master — `/dev/ptmx`
is a baseline `filesystem.allow` entry — and the backend library adds tty
*ioctl* rules for slave paths, but nothing granted read or write on the slave
itself. Directly confirmed in a running sandbox: `/dev/ptmx` was readable, and
opening `/dev/ttys000` was refused.

**Fixed by one rule, through the same seam as the entry above.** This entry
used to say devcroft could not close it alone, because baseline grants are
literal paths and the slave is allocated per session. The pattern rule it
needed is expressible as a raw platform rule:
`(allow file-read* file-write* (regex #"^/dev/ttys[0-9]+$"))` — the
library's own regex, the one it already uses for `file-ioctl`, so a slave the
library would not let `ioctl` is not one this lets `open`
(`policy::capability_set::grant_pty_slaves`). Measured with
`tests/shell_up.rs`, whose macOS skip is removed: a real flox sandbox with a
pty session passes; with the rule commented out the same test fails at the
spawn. Granting all of `/dev` would have been the far larger widening this
entry warned against, and was not needed.

## A daemon outlived `down` on macOS — fixed, with limits

Measured on `macos-arm64` (macOS 15.8.3, Seatbelt, 2026-12-12): opencode
2.5.1's `opencode service start` leaves `opencode serve --service` running
after the session that started it, and it kept running after `down` and
`up --recreate`. It calls `setsid`, so it was in no session's process group
and the keeper's `kill(-pgid, …)` missed it. On Linux the sandbox's PID
namespace ends it with the keeper, where the host allows one.

macOS has no PID namespace and no subreaper. The keeper now carries
`DEVCROFT_SANDBOX_ID` (a hash of the sandbox's state directory) in its
environment, and every process the sandbox starts inherits it. `down`,
`rm`, `up --recreate` and stale-keeper recovery read the initial
environment of each of your processes (`sysctl(KERN_PROCARGS2)`) once the
keeper has stopped, and end those that carry the mark: SIGTERM, then
SIGKILL after the grace period. A process that left its session but not
the sandbox's lifetime is still yours until then: `exec` ending doesn't
stop it.

What the search can't find: a process that re-executed itself with an
environment without the mark, and a SIP-protected binary, whose
environment the kernel withholds. On Linux without a PID namespace
(`doctor` says which), nothing ends such a process yet.

## `network.ports` is all-or-nothing on macOS

`network.ports` is documented as an allowlist: the sandbox may listen on the
ports it names and no others. That holds on Linux, where Landlock's `NetPort`
scopes `bind` per port. **It does not hold on macOS**, and the capability matrix
claimed it did while carrying its own note that nobody had checked.

Seatbelt has no per-port form of `network-bind`. Granting any port therefore
emits a blanket `(allow network-bind)` / `(allow network-inbound)` — the backend
library's own source says so in as many words — and every other port becomes
bindable too. Measured: with `ports = [X]` declared and `network.default =
"deny"`, a probe bound an *ungranted* port successfully.

The outbound half is unaffected and does hold: a deny-default sandbox on macOS
still cannot connect out to an ungranted destination (asserted by the same test,
not gated).

`up` now warns when a manifest asks for this on a host that cannot deliver it —
`network.ports (per-port listen scoping)` — and `devcroft doctor` reports
`network-block-and-ports` as `enforced (degraded)` on macOS with the reason
named. Closing it properly would need something Seatbelt does not offer; the
honest position is the declared degradation.

## `network.loopback = "any"` is Linux-only

`network.loopback = "any"` lets a sandbox bind and connect on any loopback
TCP port, including one the kernel picks (`bind 127.0.0.1:0`). The
Antigravity CLI needs this for its embedded language server. On Linux it is
safe because every `default = "deny"` sandbox has a network namespace of its
own with no route out. The key removes Landlock's TCP port filter entirely
and leans on that namespace (`allow-loopback-ephemeral-ports`).

**macOS refuses it at `up`**, by name. Seatbelt can express `localhost:*`,
but a macOS sandbox shares the host's loopback, so that grant would reach
every service listening on your Mac's loopback rather than only the
sandbox's own. The same refusal applies on a Linux host that cannot create
network namespaces, and with `network.default = "allow"`.

How much the namespace matters was measured, not assumed. With the refusal
bypassed and no namespace, an `"any"` sandbox connected to `1.1.1.1`
directly, past the egress proxy (`tests/loopback_any_port.rs`'s teeth-check).

The consequence: Antigravity does not run in a devcroft sandbox on macOS;
the macOS run of the agent matrix refuses it at `up` (measured 2026-12-06 and
2026-12-13, [agents.md](agents.md#macos)). What would change that is a flag in
`agy` that fixes its language server's ports. None exists in 1.4.1 or 1.5.6.
agy 1.6.3 (measured 2026-12-23 on macOS 27.3, through `agent run` from a user
recipe pinning its GitHub release) still listens on `127.0.0.1:0`: Seatbelt
refuses the bind (`listen tcp 127.0.0.1:0: bind: operation not permitted`),
and the binary has no flag or setting for that port. Declaring a port in
`network.ports` wouldn't help: as with opencode below, the bind would succeed
and the connect to the ephemeral port would be refused.

opencode 2.5.1 hits the same limit on macOS (measured 2026-12-12). When its
background service isn't running, `opencode run` and its interface start a
private server with `serve --stdio --port 0`, a port the kernel picks; `--stdio`
carries only the readiness report, and the server has no Unix-socket mode. With
no port declared, the bind is refused (`Failed to start server. Is port 0 in
use?`). With one port declared, the bind succeeds, because Seatbelt can't scope
a listen to a port, but the client's connect to that ephemeral port is refused
(`EPERM`). The background service takes a fixed port: with
`network.ports = [4096]`, `opencode service set port 4096` and
`opencode service start` before `opencode run`, the run reached OpenAI through
the broker with the host's key. That isn't how `agent run` starts the agent,
the service outlives the session until `opencode service stop`, and on macOS
one declared port opens every port to listening on the host's shared loopback.
So the opencode recipe stays unqualified on `macos-arm64`.

## The session locale is checked on macOS only, and its tables are the host's

A session starts with `LANG=C.UTF-8` unless the provider or the manifest sets
`LANG` or `LC_ALL` (`add-session-locale`). `up` resolves it once. The invoking
shell's `LANG` never reaches a session, and neither does an SSH client's:
the SSH server accepts `TERM` only. A project that wants the host's value
declares `[env] forward = ["LANG"]`. A project that wants another locale sets
`[env] vars = { LANG = "ro_RO.UTF-8" }`. `status` and `doctor` show which
locale a sandbox got and where it came from.

On macOS, every sandbox reads `/usr/share/locale`, read-only, with origin
`env:locale`. `up` refuses a manifest value that isn't there, at layer
`config` (exit 2). Measured 2026-12-13 on macOS 15.8.3 with the pixi and
`test` rows:

- the default reaches `exec`, SSH sessions and hooks, while the invoking
  shell had `LANG=ro_RO.UTF-8`;
- an SSH client sending `LANG` and `LC_ALL` gets `C.UTF-8`;
- `ro_RO.UTF-8` from the manifest takes effect;
- `xx_YY.UTF-8`, set or forwarded, fails `up` and leaves the running sandbox
  as it was;
- writes under `/usr/share/locale` and reads of `/usr/share/i18n` are denied.

What remains:

- **Linux doesn't check yet.** devcroft can't yet tell which C library a
  Linux environment loads (task group 4). So no default is applied there,
  and a manifest value passes unchecked. Each case prints one warning.
- **The tables are the host's.** Collation and character classes follow the
  host's macOS version, not a closure. That is consistent with `libSystem`,
  which is the host's too, but it isn't reproducible across hosts.
- **The provider's value isn't checked.** A provider that sets a locale its
  environment doesn't define still gets it.

## MariaDB's installer cannot look up the host name in a macOS sandbox

`mariadb-install-db` stops: `Neither host '<name>.local' nor 'localhost' could
be looked up`, from its `resolveip`. With `--force` it installs, and the
server and a client run (measured 2026-11-26, MariaDB 11.4.12 from nixpkgs).
Not yet attributed. The `brew` applet passes `--force` on macOS when it
initializes mariadb's data directory (measured 2026-12-13, mariadb 13.1.2).

## Literal temp paths on macOS depend on the redirect library

macOS sandboxes get a private temp directory. Use `TMPDIR` for a path that
also works in Apple-signed and hardened executables. Calls outside the
library's coverage are refused when they name the host's temp directory.
The policy still protects the private temp directories managed by devcroft.

A devenv script that hardcodes `.devenv/run` should use `$DEVENV_RUNTIME`
or `$DEVENV_DOTFILE/run` on macOS. The latter points at the private runtime
for that sandbox. See [base-runtime.md](base-runtime.md#temporary-files-and-devenv).

Bun is one runtime the library doesn't reach. Claude Code 2.1.293 creates
`/tmp/claude-<uid>` by that literal path, and the `mkdir` fails with
`EPERM: mkdir '/tmp/claude-501'`, though a shell's `mkdir -p /tmp/x` in the
same sandbox lands in its `TMPDIR` (measured 2026-12-06, macOS 15.8.3). The
binary is ad-hoc signed without the hardened runtime, so dyld loads the
library; why Bun's call escapes it isn't established. The remedy is the
tool's own temp variable, set to the sandbox's: `CLAUDE_CODE_TMPDIR="$TMPDIR"`,
which `devenv-claude-sample` exports from `enterShell`.

## On macOS, a file that exists under a denied directory reads as forbidden

On Linux a session sees a mount view, and a path outside it doesn't exist:
opening it fails with `ENOENT`. A macOS sandbox sees the host's tree under
Seatbelt rules, so a file that exists on the host in a directory nothing
grants fails with `EPERM` instead. A program that probes an optional file and
treats anything but "missing" as an error stops on macOS where it carries on
on Linux.

A file that does *not* exist reads as missing on macOS too: Seatbelt answers
the lookup of a missing name in a denied directory (`/private/etc`,
`/Library`, `/opt`) with `ENOENT`. The exception was a path through a root
symlink nothing let a session resolve. `/etc` is a link to `private/etc`,
and reading it is checked as `file-read-metadata` on the link, so every
`/etc/...` path failed with `EPERM` and Codex and Crush stopped on optional
configuration files that don't exist (measured 2026-12-06). The macOS
baseline now grants metadata on the `/etc` link alone
(`fix-macos-agent-baseline`), shown under `filesystem.metadata` in
`policy --render`; nothing beneath it is readable, not even a file's
attributes. `/tmp` and `/var` already resolve. What remains:

- **A file that exists stays `EPERM`.** `/etc/hosts` exists on every Mac,
  and `cat`, `stat` and `ls /etc` are refused. One agent depends on it:
  agy 1.6.3, a Go binary, failed to resolve `localhost` for its language
  server (`listen tcp: lookup localhost: no such host`), because the system
  resolver can read neither `/etc/hosts` nor reach `mDNSResponder` (measured
  2026-12-23). With `GODEBUG=netdns=go`, Go's own resolver answers
  `localhost` without the file, and agy reached its next limit, the
  ephemeral port ([above](#networkloopback--any-is-linux-only)).
- **`/home` stays unresolvable.** It's a link to `/System/Volumes/Data/home`,
  and nothing grants its metadata, so every `/home/...` path fails with
  `EPERM`. No measured agent used it.

## PostgreSQL cannot start in a sandbox on macOS — cause isolated, one rule away

Its postmaster fails during `initdb`'s bootstrap:

```
FATAL:  could not create shared memory segment: Operation not permitted
DETAIL:  Failed system call was shmget(key=..., size=56, 03600).
```

**The cause is now known: the sandbox denies System V shared memory, and
the backend library's Seatbelt profile never allows it.** `nono` 0.74.0 (and 0.77.0, and 0.82.0, now pinned — unchanged)
emits `ipc-posix-sem`, `ipc-posix-shm-read-data`,
`ipc-posix-shm-write-create` and `ipc-posix-shm-write-data` — the whole
POSIX family — and no System V operation at all. Under its
`(deny default)` profile, `ipc-sysv-shm` is therefore denied.

Measured three ways, each tighter than the last.

**1. The syscall, with an existing segment, same key, same user:**

| call | host | sandbox |
|---|---|---|
| `shmget(K, 56, IPC_CREAT\|IPC_EXCL\|0600)` | `EEXIST` | **`EPERM`** |
| `shmget(K, 56, IPC_CREAT\|0600)` | ok | **`EPERM`** |
| `shmget(K, 56, 0600)` — lookup only | ok | **`EPERM`** |
| same, but a **fresh** key | ok | **ok** |

**2. The rule, isolated under `sandbox-exec`** with a segment created
outside:

| profile | result |
|---|---|
| `(allow default)` | works |
| `(deny default)`, no IPC allow | `EPERM` |
| `(deny default)` + `(allow ipc-sysv-shm)` | works |

**3. Real postgres, end to end.** One profile, one rule of difference:

```
(allow default) (deny ipc-sysv-shm)  -> FATAL: could not create shared memory
                                        segment: Operation not permitted
(allow default)                      -> database system is ready to accept
                                        connections
```

**Why four earlier measurements said Seatbelt was innocent, and why that
is the lesson here.** `ipc-sysv-shm` gates access to an **existing**
segment, not the creation of a fresh one. Every earlier probe used a
fresh key — including the one that explicitly denied `ipc-sysv-shm` and
watched `shmget` succeed anyway. All of them exercised the one path that
is permitted, so all of them passed, and the conclusion "Seatbelt does
not gate this at all" followed from a control that could not fail. A
probe has to be able to reproduce the failure before its success means
anything.

**A second effect masked it further, and this one changed the errno.**
Every failed attempt leaks its 56-byte segment. macOS's `kern.sysv.shmmni`
is **32**; a day of failed runs had filled it, at which point the same
call returns `ENOSPC` — *"could not create shared memory segment: No
space left on device"*, whose own hint points at `SHMMNI` and away from
permissions entirely. The earlier entry's reasoning that exhaustion was
not the cause was correct (measured: per-process `kern.sysv.shmseg` = 8
and system-wide `shmmni` both yield `ENOSPC`, never `EPERM`) — but with a
full table the primary failure is invisible behind the secondary one.
`ipcrm` the leaked segments before investigating anything here.

**The fix is one Seatbelt rule, and devcroft *can* emit it — this entry
said otherwise, wrongly.** `CapabilitySet::platform_rule` injects a raw
SBPL rule and the library appends it after its own (see "Host binaries
execute on macOS" above, which is closed through exactly that seam).
`platform_rule("(allow ipc-sysv-shm)")` is the whole mechanism. What is
**not** decided is whether devcroft should emit it: System V IPC is a
global namespace with no per-sandbox scoping, so granting it is a real
widening, and the manifest has no key to ask for it. That is a policy
decision, not a blocker, and it is left open here rather than made by a
drive-by. The upstream draft at
[nono-sysv-ipc-issue.md](nono-sysv-ipc-issue.md) is accordingly a request
for a *typed* capability — so the grant shows up in the capability model
rather than as an opaque string — with the raw rule declared as the
workaround it is. Linux is unaffected: Landlock does not mediate SysV IPC.

**Confirmed through a second provider.** devbox's `postgresql` plugin
fails identically — `devcroft exec -- initdb` inside a devbox sandbox
produces the same `shmget` EPERM on the same 56-byte segment. Nothing
about the two providers is shared at this level, which is what makes the
second reading worth having: the cause is the profile, not a provider's
own arrangement.

Worth knowing for that provider specifically: devbox's plugin creates the
data directory in no hook at all. `devbox info postgresql` says *"To
initialize the database run `initdb`"*, and the generated `.hooks.sh` is
zero bytes — so this is not an instance of the service/hook ordering
defect, which a first reading of it assumed. The `mysql` plugin, which
ships a `setup_db.sh`, is.

**Found alongside it, and separate:** `initdb` also emits
`Error opening /private/var/select/sh: Operation not permitted`, many
times, from inside the sandbox. `/var/select/sh` is macOS's shell
selector. It is not fatal — postgres reaches "ready to accept
connections" with those errors still present — but it is a baseline grant
missing for the same reason `/tmp` was, and it is noise in every log
until it is granted.

## A grant does not cover the symlinked spelling of its own path on macOS — half fixed

devcroft canonicalized every filesystem grant before handing it to the backend,
so the compiled policy named `/private/tmp/proj` where the manifest (or the
shell, or `$TMPDIR`) said `/tmp/proj`. On Linux that is invisible, because the
paths involved are not symlinks. On macOS `/tmp` → `/private/tmp` and `/var` →
`/private/var` both are, and the sandbox denied the un-canonicalized spelling of
a path it had granted.

**Fixed by emitting both spellings**, which is exactly what this entry already
proposed: `policy::capability_set`'s grant path now hands nono the literal path
as well as the canonical one whenever they differ. The canonical rule is
unchanged, so nothing that worked before can regress; the literal rule is
additive. nono keys its macOS dedup on `original` precisely so the two survive
as separate rules — devcroft canonicalizing first meant nono only ever saw one
spelling, and the distinction it preserves had nothing to preserve.

Two measurements from the fix, worth keeping because one of them corrects a
natural reading of the old title:

- **Seatbelt does resolve symlinks when matching.** A `deny` on the canonical
  path refuses the symlinked spelling too. So the problem was never that
  Seatbelt matches literally — it was that the *symlink component itself* was
  never granted. With `/var/folders/…/T` granted and canonicalized away,
  `ls -ld /var` returned `Operation not permitted`: nothing named `/var`, so it
  could not even be stat'd, and no path through it could be resolved.
- **`sandbox-exec` cannot be used to probe this.** A `(deny default)` profile
  makes the process hang rather than fail, surviving a `kill -9` watchdog, so
  hand-written probe profiles report nothing. The instrument has to be
  devcroft's own compiled policy.

**A second instance, found by `add-devenv-provider` and not specific to a
user's own code.** devenv wraps every project's `enterShell` in a generated
preamble that does `mkdir -p /tmp/devenv-<hash>` and links the result into
`.devenv/run`. Inside a sandbox on macOS that step fails — `/tmp` is the
symlinked spelling; `/private/tmp` works — so devenv's runtime directory is
not created. It surfaces in the sandbox log rather than failing `up`, because
devenv's hook does not stop at the first error. Nothing devcroft supports
today reads that directory (devenv services are not supported), so the
consequence is currently confined to the log, but it is the same one-line
cause as above and closing it closes both.

**Fixed for grants devcroft emits (`fix-symlinked-grant-spelling`).** The
backend library was already emitting a rule for each spelling of a filesystem
grant when they differ — the same `original`/`resolved` pair it uses for unix
sockets. devcroft was canonicalizing one step before the call, so `original ==
resolved` and that branch never fired. It now hands over the manifest's own
spelling and lets the library canonicalize, which it does atomically anyway.

Measured A/B on one sandbox, granting `/tmp/dcspell-probe`: before, writing via
`/tmp/…` was denied and via `/private/tmp/…` worked; after, both work.

**The instance that shows it is not cosmetic: a devenv postgres cannot
start.** Built as an end-to-end check — a devenv project with
`services.postgres.enable`, a `clients` table, and a Go server listing
it. Everything devcroft owns worked: the integration's postgres was
captured as a service the project never wrote by hand, its readiness
probe was carried, the dependent was emitted as `process_healthy`, and
process-compose logged *"web is waiting for postgres to be healthy"*.

postgres then failed, five restarts and out. `PGHOST` is
`/tmp/devenv-<hash>/postgres` — devenv puts its runtime directory under
`/tmp`, so that is where the postgres socket goes, and inside the sandbox
`/tmp` is denied:

```
ls: cannot access '/tmp/devenv-827aed2/postgres': Operation not permitted
```

So the failure is visible and correctly attributed — `service postgres:
failed (exit 1)`, `service web: skipped (dependency failed)` — but the
stack cannot run. This is the ordinary shape of a devenv project with a
database, which makes this half of the gap a functional blocker rather
than log noise.

Worth recording about the attempted workaround too: granting the runtime
directory explicitly via `[filesystem] allow` did **not** fix it and made
things worse — the supervisor then failed with `getcwd: cannot access
parent directories` and `ln: failed to access '…/.devenv/profile'`,
suggesting the declared grant interacts with the default project-root
grant in a way that was not investigated. Noted as unexplained rather
than diagnosed.

**A third instance, and this one is a third party's default.**
process-compose writes its own log to `/tmp/process-compose-<user>.log`
and exits *fatally* when it cannot — measured inside a sandbox. devcroft
passes `-L` so its own supervisor avoids it, but anything else in a
sandbox that assumes `/tmp` is writable hits the same wall, and the
pattern is now: user code, provider-generated code, and third-party
defaults.

**Still open for the baseline's own grants**, and the cases are worth
keeping apart because they share a symptom. devenv's generated `enterShell`
preamble does `mkdir -p /tmp/devenv-<hash>` and still fails, because `/tmp`
itself is not a manifest grant — it comes from the backend's baseline group
set, whose paths devcroft neither chooses nor spells. That half is
`own-policy-baseline`'s or upstream's: the library emits both spellings for
capabilities it is handed, so the question is why its own baseline grants only
one.

What it unblocked: `swift build` inside a sandbox on macOS, which failed because
the Swift driver derives its scratch directory from `_CS_DARWIN_USER_TEMP_DIR`
— spelled `/var/folders/…` — and no grant devcroft could compile was reachable
under that name.

## `swift build` in a sandbox needed three things the manifest had to declare — now none

**Research builds only.** A standard build has no swift provider and
refuses `provider = "swift"` (`exclude-swift-from-standard-build`); this
entry records the provider behind the `research-swift-provider` feature.

An earlier version of this entry listed what a project had to put in its
own manifest before `env.provider = "swift"` would build: two Darwin
per-user directories granted read-write (`/var/folders/…/T` and `…/C`,
machine-specific, "no environment variable overrides either"),
`swift build --disable-sandbox` typed by hand, and `/usr/share` plus
`/var/db/timezone` read-only for date formatting. Every item was a real
measurement; every conclusion was wrong, and the two write grants were
exactly the widening the artifact tier exists to avoid.

Measured again on Xcode 26.3 (the provider had only met Command Line
Tools before), with the project root as the manifest's only grant:

- **The per-user directories are not needed.** `CLANG_MODULE_CACHE_PATH`
  moves the module cache the *manifest* compile writes (whose flags are
  SwiftPM's, not the user's — that is why `-module-cache-path` could not
  reach it), and `xcrun_db` — lowercase, undocumented, read out of
  `libxcrun.dylib`'s strings — moves `xcrun`'s lookup cache. With
  `TMPDIR` and `SWIFTPM_BUILD_DIR`, every write lands under `.build/` or
  `.devcroft/swift/`. The provider sets all four.
- **`--disable-sandbox` and `--cache-path` are added by a shim** the
  provider writes at `.devcroft/swift/bin/swift`, first on `PATH`, for
  `build|run|test|package` only; `up` prints what it does. SwiftPM has no
  environment lever for either (`strings swift-build | grep ^SWIFTPM_`
  lists neither).
- **`/usr/share/icu` and `/var/db/timezone` are the provider's grants**,
  not the project's: Foundation's data, and an empty formatted date
  without ICU is a property of every Foundation program, not of one
  manifest.

`samples/swift-spm-sample/devcroft.toml` is `allow = ["."]`, and
`tests/swift_provider_e2e.rs` asserts a plain `swift build` and
`swift run` succeed that way — the assertion the file's own header used
to say it could not make.

What Xcode added, each found by a build failing, each now a
`provider:swift` read-only grant: the bundle's `Contents` (`xcodebuild`
links `SharedFrameworks`, a sibling of `Developer`), the license record
(a sandboxed `xcodebuild` that cannot read it says the license is
unaccepted when it is), `/Library/Apple` (`MobileDevice.framework`,
behind a `/System` symlink, without which the plug-in scan fails),
`/var/select` (macOS's `/bin/sh` reads it to pick a shell; `xcrun`'s
`sh -c` failed without it), and `/usr/share/firmlinks` — FSEvents'
firmlink table; `xcodebuild -find swift` segfaulted in
`DVTFilePathEventWatcher` without it, and no subdirectory of
`/usr/share` sufficed where the one 680-byte file did.

## A home-relative `filesystem` grant has no effect on macOS — closed

**Closed by `remove-manifest-filesystem`**: `[filesystem]` was removed from
`devcroft.toml`, so projects can no longer declare home-relative grants in the
manifest. (A sandbox's home directory stays denied by the baseline except for a
provider/runtime rule validated by effective-grant component checks.)

## No inter-sandbox process visibility separation — fixed on Linux where the host allows

**Fixed by `add-up-pid-namespace` (2026-10-18)** on a Linux host that can
mount a fresh procfs in a user and PID namespace: the keeper runs under a PID 1
of its own (fleet's init helper), the view's `/proc` is that namespace's, and a
session lists the sandbox's processes and nothing else
(`tests/up_pid_namespace.rs`). Fleet agents always had this. **Still open**
on macOS, and on a Linux host that masks `/proc` (Docker without `--security-opt
systempaths=unconfined`), where `up` warns once and the rest of this section
applies unchanged.

Landlock hides nothing: sandboxes share the host's raw process namespace.

What this means in practice turned out narrower than originally assumed,
though. On a Landlock **ABI V6** host (`doctor` reports the ABI level; this
repo's own devcontainer is V6), `tests/process_tier_landlock_boundaries.rs`
proves live that a sandboxed process can neither `kill()` nor read
`/proc/<pid>/*` for a process outside its own sandbox — V6's signal-scoping
LSM hook and the default-deny filesystem policy (which covers `/proc` like
any other ungranted path) close both, even with no PID namespace to enforce
it structurally. This is kernel-version-dependent, not a blanket guarantee:
older kernels without ABI V6 would plausibly still allow it, and `doctor`'s
ABI line is how to know which regime a given host is in.

## Signal isolation on macOS: measured enforced, and the claim was half wrong

`backend_capabilities` carried this as `unverified` on macOS — *"Seatbelt
signal scoping is configured identically via the same `set_signal_mode`
call, but has not been run on a macOS host."* It has been run now
(2026-09-13, aarch64-darwin, two live sandboxes):

| from | to | result |
|---|---|---|
| sandbox `sig1` | a process on the host | **`EPERM`** |
| sandbox `sig1` | a process inside sandbox `sig2` | **`EPERM`** |
| sandbox `sig1` | its own child | OK |
| the host | a process inside a sandbox | OK |

**The cross-sandbox row is the one that matters**, because it is what the
fleet story needs: one agent must not be able to kill another's
processes. It holds. The third row is the control that keeps the second
from being vacuous — a blanket denial would also have produced `EPERM`
there, and would have broken every session.

**The fourth row contradicts what devcroft claimed.** The capability's
description said a sandboxed process cannot signal out *"and nothing
outside can signal into it"*. The second half is false, and it cannot be
otherwise: an unsandboxed host process is under no profile, so there is
nothing to enforce against it. `down` depends on exactly that — it
signals the keeper directly.

So the description is corrected to state one direction rather than two,
with a note not to restore the other half from argument. The status moves
to `enforced`, on the direction that was actually claimed and actually
measured. **Linux's half of that sentence was never measured either**;
its status is unchanged, but the over-claim was platform-independent and
is now gone from both.

## Domain filtering: enforced on Linux, and now measured enforced on macOS too

`add-egress-proxy` shipped a real, enforced domain filter on Linux —
Landlock `NetPort` gates every `connect()` except to a resident, per-session
-authenticated proxy, which decides by hostname. `docs/decisions.md`'s
older framing, that domain filtering everywhere was merely cooperative, no
longer describes Linux.

**macOS was the open half, and it is now measured — the answer is
"enforced", which is the opposite of what devcroft was telling its
users.** The question was whether Seatbelt's `NetworkMode::ProxyOnly`
narrows anything or merely adds a permissive rule. Measured on
aarch64-darwin, in a live sandbox with `network.default = "deny"` and
`network.allow = ["example.com"]`:

| probe | in the sandbox | same probe on the host |
|---|---|---|
| raw `connect()` to `1.1.1.1:443`, `8.8.8.8:443` | `EPERM` | connected |
| raw `connect()` to `127.0.0.1:54321`, a live listener that is **not** the proxy | `EPERM` | connected |
| `CONNECT example.com:443` through the proxy | `200 Connection Established` | — |
| `CONNECT cloudflare.com:443` through the proxy | `502 Bad Gateway`¹ | — |

¹ devcroft's own proxy answered `502` then. Since `add-agent-workload` 4b.0
the proxy is `nono-proxy`, which answers `403 Forbidden` naming the host;
the refusal is the same decision, and the row is not re-measured on macOS.

Both halves hold: the kernel refuses egress that does not go through the
proxy, and the proxy refuses hosts the manifest did not allow.

**The loopback row is the one that settles it.** A rule that merely
allowed the proxy without narrowing anything would have left every other
local port reachable — and that was a live possibility rather than a
pedantic one, because macOS genuinely lacks per-port scoping for
`network.ports` (see the entry above), so the two could easily have
shared that limitation. They do not.

`up` warned, until this was measured, that "a process that bypasses the
proxy can reach any host". That sentence was false on this platform, and
it is the rarer failure: devcroft *under*-claiming, and telling users to
distrust something that works. It is removed, and
`backend_capabilities`' macOS status moves from `unverified` to
`enforced`.

Worth keeping for the method: that entry carried an explicit instruction
not to resolve the question from argument, and both readings had a
plausible case — `policy::degraded` asserted cooperative, the library's
own `ProxyOnly` doc comment read as scoped. Argument would have picked
one. It took four probes and their host controls to know which.

**Still not covered by a test.** `tests/egress_proxy_e2e.rs` asserts the
Linux half and self-skips on macOS, because it needs `127.0.0.3` and
`127.0.0.4` loopback aliases that only Linux assigns automatically;
adding them on macOS needs root, which a test may not take. The macOS
result above is a measurement in this log, not a regression guard, and
that gap is the honest state.

On Linux, the original assumption was that a process could always bypass a
domain allowlist with a raw socket straight to an unresolved IP.
`tests/process_tier_landlock_boundaries.rs` tested that directly and found
it doesn't hold: `policy --render` shows `network.block: true` even with an
allowlist set, and a raw socket to an IP unrelated to any allowed domain
gets a kernel-level `Permission denied` — nono's own Landlock network
scoping, not an unenforced proxy hint the socket simply never talks to.
**DNS rebinding is closed, and by construction rather than by care.** A
sandboxed process cannot resolve names at all — measured: `gethostbyname`
inside a sandbox raises `gaierror`, because DNS is UDP and the sandbox's
network namespace has no route out. Every name is resolved host-side, by
the proxy, which then dials the addresses it just checked rather than
resolving a second time. Rebinding needs the *client* to resolve, and it
cannot. This is a stronger position than pinning a synthetic `/etc/hosts`
(what `sandlock` does), which constrains the client's resolution rather
than removing it.

**Same-IP virtual hosting is still open**, and it is the narrower thing
that remains true. If an allowed name and a disallowed one share an
address, a client that asks for the allowed name gets a TLS tunnel to
that address and can send whatever `Host:` header it likes inside it. The
proxy decides by the name in `CONNECT` and does not inspect the tunnel —
TLS interception is an explicit non-goal. Untested, and not claimed as
safe.

## An agent working in your real directory cannot be rolled back

devcroft confines *where* a sandbox can write — the project root and
little else. It does not version what happens inside that root. An agent
that deletes the wrong files, or refactors 200 of them badly, has done so
to your actual working tree, and devcroft offers no undo.

The mitigation is the obvious one and it does work: commit before letting
an agent loose. It is recorded as a gap anyway because the tool's own
pitch is unattended agents, and "remember to commit first" is exactly the
kind of instruction that fails at the moment it matters.

Two mechanisms would close it, neither built:

- **Per-agent git clones** (`add-linux-agent-fleet` D7, and implemented on
  the `fleet/workspace-isolation` branch). Rollback by discarding the
  clone. Covers the fleet case completely and the single-sandbox case not
  at all, since there you are deliberately working in the real directory.
- **Snapshots** — fleet task 34 names nono's content-addressed `undo`
  module as the candidate, deferred there as "an optimisation on top" of
  clones. This is the one that would cover working in place.

A third approach exists and was considered and rejected: copy-on-write via
seccomp interception of filesystem syscalls, as `sandlock` does. See
[prior-art.md](prior-art.md) for why — briefly, it requires a supervisor
outside the sandbox whose death would break the sandbox's ability to
compute, which devcroft currently has no component of.

## An agent built on Bun cannot start in an `up` sandbox — fixed where the host allows

**Fixed by `add-up-pid-namespace` (2026-10-18)** wherever the section above is:
with a procfs of its own, the sandbox is granted `/proc` (origin
`pid-namespace`), and Claude Code 2.1.302 runs in an `up` sandbox with nothing
in the manifest for it. What follows is still true of a host that falls back.

Measured 2026-10-18 (`add-agent-workload` 6.3): Claude Code 2.1.302, installed
by npm inside a flox sandbox, aborts in 3 ms (`SIGABRT`). It is a Bun binary,
and Bun reads `/proc/self/maps`, `/proc/self/cgroup`, `/proc/self/stat` and
`/proc/stat` at startup; Landlock refuses all of them, because nothing grants
`/proc`. A rule on `/proc/self` does not help: it binds the pid directory of
the process that adds the rule, not of the agent.

Granting `/proc` makes it run, and **that is not done in `up` without a PID
namespace on purpose.** An `up` sandbox that falls back to the host procfs
does not grant `/proc` because a bind-mounted host `/proc` would let it read
`/proc/<pid>/environ` of every process its user owns. The default deny on
`/proc` is the protection the "No inter-sandbox process visibility separation"
section above relies on; `/proc` is granted only alongside a fresh PID
namespace (`origin: pid-namespace`).

Fleet agents are not affected: each is under a PID 1 of its own PID namespace
with a fresh procfs, so its policy grants `/proc` (origin `pid-namespace`) and
the grant shows only the agent's own processes.

Fixed on the way, for both: a provider's `SSL_CERT_FILE` naming the host's CA
bundle outside the view (now granted, origin `trust-store`), and no `sh` on
`PATH` and a `SHELL` naming a host path (devcroft's resolved shell now ends
`PATH` and is `SHELL`).

**On macOS a Bun agent from a closure aborts on the ICU data.** There is no
procfs to need, but on macOS Bun formats numbers with the system's ICU, whose
library (`/usr/lib`) the baseline grants and whose data (`/usr/share/icu`) it
doesn't. Claude Code from `devenv-claude-sample` aborts with
`TypeError: Failed to format a number` (measured 2026-12-06 and again on
2026-12-13). devcroft grants that data only where something names it, as an
agent recipe's `system_data = ["icu"]` (opencode's does; Claude Code's is
`add-claude-agent-recipe` 1.3), and a closure's agent has no recipe.

## mise: confined materialization, and what remains outside it

`env.provider = "mise"` installs via confined materialization (`__materialize`)
and covers every backend in `mise.lock`:

- **Tools & options:** `http:`, `aqua:`, `github:`, `core:*`, `npm:`, `cargo:`,
  `pipx:`, `conda:`, bare registry names, lock sidecars (`.mise/locks`),
  `postinstall` and safe `install_env`.
- **Lock:** `mise.lock` (v2–v4) matching each requested tool, using HTTPS URLs
  without userinfo or fragments and checksums where recorded.
- **Hosts:** native ARM64 only (`macos-arm64` or glibc `linux-arm64`).

What remains refused or limited:

- **x64 and musl hosts are refused** pending their runtime qualification rows.
- **`version`-pinned tools depend on upstream resolvers for transitive deps:**
  tools whose `mise.lock` entry records only a version (`pin: version`, such as
  `npm:`/`cargo:`/some `core:` shapes) warn at `up` and reuse the sealed
  object until the lock changes or `devcroft up --recreate`.
- **No brokered downloads for mise yet.** A lock naming a host configured in
  `[[credentials.broker]]` is refused by name (`mise` does not attach the
  proxy token header to archive fetches).
- **No host userland.** A sandbox has `[tools]`, devcroft's embedded runtime
  userland (`runtime:gen-5`), and the environment's or runtime shell. `/usr/bin`
  is never granted.
- **`mise run` is unavailable inside.** The host mise binary and its task
  runner are not granted, so `[tasks]` is carried nowhere. Run the command
  directly. `doctor` says so.
- **`[env]` is a subset.** It accepts literals, `false`, `_.path`, dotenv
  `_.file`, `_.source` and `{{config_root}}`. Other templates, plugin
  directives and non-dotenv files are refused.
- **No services yet.** `[daemons]` is refused until `add-mise-daemons`.
- **No fleet.** A fleet agent on a mise project is refused.

## pixi: confined materialization, and what that leaves out

`env.provider = "pixi"` installs via confined materialization (`__materialize`)
on native ARM64 (`macos-arm64` or glibc `linux-arm64`):

- **Lock:** `pixi.lock` in format 7.
- **Packages:** Conda packages (including `run-post-link-scripts`) from any
  HTTPS host, hashed HTTPS PyPI wheels and sdists, `git+https` VCS packages,
  and in-tree/editable dependencies (including `pixi init --format pyproject`).
- **Authenticated Conda channels:** supported via `[[credentials.broker]]`
  (`header = "authorization"`, no placeholder); macOS keychain services are
  denied during `__materialize`.

What remains refused or limited:

- **x64 and musl hosts are refused** pending runtime qualification rows.
- **`version`-pinned in-tree/VCS dependencies:** objects with in-tree editable
  dependencies key to the canonical project root and carry `pin: version`.
- **Brokered PyPI indices are refused by name** until pip/uv header routing is
  measured under `__materialize`.
- **No `pixi run`.** The host's pixi is not granted, and tasks are not
  carried. Run the command directly.
- **A dlopen'd library may be missing on Linux.** The host inventory is the
  glibc family and any environment shell. Anything an environment needs beyond
  it is named in one `up` warning and not granted; tkinter's `libX11` is the
  common case. On macOS the baseline already grants `/usr/lib` and
  `/System/Library`, which covers what conda-forge binaries link.
- **Native macOS C/Rust links need opt-in SDK headers:** set
  `[env.pixi] macos_sdk = true | "<ver>"` on macOS (`host:macos-sdk (no-exec)`).
- **No fleet, no services.** A fleet agent on a pixi project is refused, and
  pixi has no service concept.

## SSH stdin a command never reads stalled its connection — fixed, with a russh fork

**Before (measured, 2026-11-20).** The keeper's SSH server wrote stdin to the
child inline, from its tokio handler. A command that did not read its stdin
blocked the handler, so the rest of its connection stopped, which for an
editor is the whole session. It also held one of the runtime's two workers,
and with it the timers of every other connection; two such commands froze
the server. Both effects were asserted against that code, and both failed
after 5 s.

**Now.** Each channel's stdin is written by its own thread. The SSH receive
window for exec/shell channels is returned only once the child has consumed
the input, so a client cannot send more than the child takes. One stalled
channel leaves its connection, the other channels and the server
responsive, and channel close still reaps the child. A client that ignores
the 2 MiB window loses its connection. The 8 MiB backlog limit with exit
status 255 is a backstop behind that: no client reaches it at the current
window size. Input is never silently truncated.

**Still open: forwarded ports.** `ssh -L` channels use
russh's automatic window and its awaited channel queue. Measured on
2026-11-23 with a target that never reads: after 4.1 MiB, opening another
channel on the same connection got no answer in 5 s. With a target that
reads, it took 5 ms. Other connections were not part of that measurement.
SFTP goes through the same `into_stream()` path, but was not measured.

**The cost.** russh 0.62.5 cannot do this: it returns window credit on
receipt, with one target window per session. devcroft therefore carries a
fork, `vendor/russh`, published as `devcroft-russh`. The fork has to be
rebased whenever russh is upgraded, and it has to be published before devcroft.
The change came from `experiments/microvm`, where it was qualified first
(native OpenSSH at 16 MiB both ways; nonreading-stdin multiplex runs ten
times in a row). The upstream request is drafted at
`docs/russh-consumed-input-windows-issue.md`.

`devcroft exec` and `shell` do not use SSH. Their stream is bounded end to
end, and a signal that cannot be queued ends the session.

## No cgroup resource limits

A runaway build in one sandbox can affect the whole host — nothing today
caps CPU or memory per sandbox. Planned: cgroup v2 scope units per keeper
on Linux; no macOS equivalent exists. Also fleet's subject
(`add-linux-agent-fleet` task group 1).

## Provisioning: project shell is confined, resolution is not

What changed (`sandbox-provisioning`): no provider runs project shell on the
host any more. The activation script — flox's `[hook].on-activate`,
devenv's `enterShell` — runs in a process of its own, inside the sandbox's
filesystem policy, with no network except `[provisioning.network] allow`
through a proxy of its own. devbox's `init_hook` never runs, and nix's
`shellHook` comes back as data and never runs. The keeper adopts what the
script exported. `policy --render` shows the provisioning context and `up`
says what it ran under.

**What still runs host-side is resolution itself**, before any boundary
exists, and `policy --render` names it per provider ("resolution: …"):
`nix print-dev-env --json`, `devenv build shell`/`eval`, flox activating a
hook-free copy of the environment, `devbox shellenv --pure`. Two of those
evaluate the repository's own Nix (`flake.nix`, `devenv.nix`). They run no
project shell, and they do hold the Nix daemon's authority to realise
packages. The constraint there is Nix's evaluator, which devcroft relies on
rather than enforces. That half of provisioning cannot be confined without
taking the daemon away from it, and the daemon is what materialization
needs (design.md P6 measured each provider).

**Project code never holds package-manager authority**, and that is
enforced:
- the mount view never contains the daemon's socket;
- `up` refuses at layer `config` a manifest grant that would put the socket,
  or a writable store, in the sandbox — measured, before this check a grant
  of `/nix/var/nix/daemon-socket` let a devenv `enterShell` query the daemon;
- a hook that tries to install a package fails at layer `provider`, told to
  declare it in the environment instead, not to grant anything.

### How this differs from running the hook by hand

A hook that worked in your shell can behave differently here, by design:

- **`HOME` is the sandbox's** (`.devcroft/<name>/home`, kept across runs).
  A write to `~/.gitconfig`, `~/.npmrc` or a symlink dropped in `~`
  succeeds and lands there; your real home is untouched. A *read* of a file
  only your real home has finds nothing.
- **No network unless declared.** `npm ci` or `pip install` in a hook needs
  its registry in `[provisioning.network] allow`. That allowlist is not the
  runtime's: sessions do not get it, and the hook does not get
  `[network] allow`.
- **Host tools are not there.** The hook's commands come from the
  environment's closure; `/usr/bin` and `/etc` are not in the view. Neither
  is `/etc/nix/nix.conf`, so `nix` called from a hook runs with defaults.
- **It cannot install packages**, as above: declare them instead.
- **Its background processes end with it** on a host that gives the sandbox
  a PID namespace; elsewhere they outlive provisioning, still confined, and
  lose the provisioning network when its proxy stops.
- **What it exports reaches sessions** — except a `PATH` entry the policy
  does not grant, which `up` names once instead of leaving it to fail
  silently.

When a hook fails, `up` says whether the policy refused it something, and
names what, or says the failure is the script's own.

### macOS: the same structure, not yet measured there

Everything above was measured on Linux. On macOS the provisioning process
gets its own Seatbelt profile, compiled from the same policy. These are the
differences the platform implies — each **unmeasured** for provisioning on a
real Mac:

- **No mount view.** An ungranted path is refused (`Operation not
  permitted`), not hidden, so a hook sees a refusal rather than a missing
  file. Attribution handles both spellings.
- **The daemon's socket is refused on the network axis, not by absence.**
  Seatbelt treats a unix-socket `connect()` as network activity, and
  provisioning always denies the network outside its proxy. So the socket
  should be unreachable there whatever the runtime's `network.default` is
  (see "Unix sockets are not mediated by Landlock", macOS half).
- **No PID namespace**, so the background-process case above is the macOS
  behaviour.
- **Home substitution is by environment** on both platforms; on macOS the
  real home stays refused by the baseline.

## A `filesystem.allow` grant for a nonexistent path is silently dropped — closed

**Closed by `remove-manifest-filesystem`**: `[filesystem]` was removed from
`devcroft.toml`, so a project manifest can no longer declare arbitrary paths
that might be missing when the backend compiles its rules.

## Zed's remote server connects and transfers but does not start

Its forked daemon exits without logging; not yet attributed to devcroft.
Zed also needs five separate `$HOME` grants, one of which is the local
editor's own data directory. VS Code and Cursor are unaffected. Full
detail: [ssh-validation.md](ssh-validation.md).

## Git's configuration and hooks stay writable inside a sandbox

A sandboxed process can write the project's `.git/hooks/` and `.git/config`.
Git runs both on the host during routine commands, without review: hooks,
`core.fsmonitor`, `core.hooksPath` and the commands that filter drivers name.
So an agent, or an accident, can plant something that runs with your
permissions the next time you run `git status` or `git commit` outside the
sandbox. This holds for every checkout today.

`add-manifest-approval` makes these paths read-only for untrusted checkouts,
and `add-file-only-workflow` makes all of `.git` read-only in a file-only
sandbox. A trusted checkout keeps them writable, so an agent can manage its
own Git setup. After unattended work, check `.git/hooks/` and
`git config --local --list`, or work in a disposable clone.

## The macOS exec redirect also answers `stat`, and loses `lstat` semantics

To let GNU make find utilities at mapped paths, the redirect library
(`src/runtime/redirect.c`) interposes `access`, `faccessat`, `stat`, `lstat`
and `fstatat`. For a mapped path, `lstat` calls `stat` and `fstatat` ignores
its `flag`, so `AT_SYMLINK_NOFOLLOW` is not honored: a program that asks about
a symlink at a mapped path sees its target, where Linux shows the link. The
archived `add-macos-exec-redirect` design lists redirecting `stat` as a
non-goal ("Exec only"). Either narrow the interposition to `access` and
`faccessat`, or specify the metadata behavior, with symlink semantics, flags
and tests.

## `up`'s tunnel hint names a command that rejects it — closed

Previously, when a sandbox had its own network namespace, `up` suggested
`devcroft ssh -L LOCAL:127.0.0.1:PORT NAME`, which `devcroft ssh` rejected
because it accepts only `[--no-up] [name]`. Fixed (`add-ux-diagnostics` D1 /
`prepare-v1-release` 4.3): `up` now suggests OpenSSH directly:

```sh
ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft
```

## Project roots overlapping baseline-denied paths are refused (`remove-manifest-filesystem` D3)

A project checkout whose canonical path equals, contains, or lies inside any
baseline-denied path (`~/.local/share/devcroft`, `~/.ssh`, `~/.aws`,
`~/.config/gcloud`, `~/.kube`), whether or not the denied path exists yet,
cannot be used as a devcroft workspace. `up`, `fleet up`, `policy --render`,
and `why` refuse it at layer `config` (exit 2) before creating state. This
closes the macOS Seatbelt divergence previously observed under `$HOME/.ssh/proj`
where writes inside the workspace succeeded while `why` reported `DENIED`.

## Linked git worktrees cannot reach the main repo's `.git/worktrees/` gitdir (`remove-manifest-filesystem` D10)

Measured on macOS ARM64 (Seatbelt, `nix` + `git 2.55.0`): a linked worktree
(`git worktree add`) has a `.git` file whose `gitdir:` points outside the
worktree to the main repository's `.git/worktrees/<name>`. Under the
workspace-scoped policy, `git status` inside the sandbox fails with exit 128
(`fatal: not a git repository: .../.git/worktrees/<name>`) because the main
repo's gitdir lies outside `workspace`. First-class worktree gitdir handling
remains unbuilt; Linux Landlock behavior is expected to deny the same lookup
when outside the worktree (unmeasured on Linux here).

## Seatbelt-confined processes can read non-SIP host `KERN_PROCARGS2` environments on macOS

Measured on `macos-arm64` (macOS 15.8.3, Seatbelt / `nono 0.82.0`,
`tests/macos_procargs_probe.rs`): Seatbelt does **not** restrict
`sysctl(CTL_KERN, KERN_PROCARGS2, pid)` for same-UID non-SIP host processes,
nor does macOS have per-sandbox PID namespace isolation:

```
procargs2 self:                    status=ok len=2196  canary_found=false
procargs2 sip_host (/bin/sleep):   status=ok len=34    canary_found=false
procargs2 non_sip_host:            status=ok len=10324 canary_found=true
procargs2 proxy (__egress_proxy):  status=ok len=10396 canary_found=true
/bin/ps -E:                        exit=126 (Operation not permitted — /bin/ps ungranted)
```

Running `/bin/ps -E` inside a standard sandbox fails only because `/bin/ps` is
outside Seatbelt's filesystem grants, not because the kernel hides host
environments: invoking `sysctl(KERN_PROCARGS2)` directly from a binary inside
the sandbox succeeds and returns the full initial `execve` environment block
for any non-SIP same-UID process (including `devcroft __egress_proxy`).
Brokered credentials delivered to `__egress_proxy` over `stdin` and set after
`exec` (and removed after `nono-proxy::start`) are not in the kernel's initial
`execve` `KERN_PROCARGS2` image, whereas any variables inherited at `spawn_at`
(such as `DEVCROFT_EGRESS_TOKEN` or unrelated host shell variables before host
helpers start with a cleared environment) remain visible there.

The keeper's SSH host private key used to be one of them: `up` passed it in
`DEVCROFT_SSH_HOST_KEY`, and the keeper's `remove_var` cleared its live
environment but not the kernel's copy. Measured 2026-12-12: a session in a
standard sandbox read `BEGIN OPENSSH PRIVATE KEY` from the keeper's
`KERN_PROCARGS2`. Fixed: the keys now reach the keeper on a pipe whose write
end `up` closes before the spawn, and the same probe finds neither variable. On Linux, `up`
isolates PID namespaces when available (see `doctor` and
[the PID namespace section](#every-sandbox-shared-the-hosts-proc-fixed)).



## brew's hosts are open to the whole sandbox, not only to `brew` (`add-brew-package-layer` D8, research build)

Under the `research-brew` feature, a deny-default sandbox with a brew prefix
allows three hosts with origin `brew:network`. They were measured on
2026-12-11 on macOS 15.8.3 (arm64), with the proxy's denial log, by
installing `jq` and `tree` from a sandbox that allowed nothing else:

| Host | Why `brew install` needs it |
|---|---|
| `formulae.brew.sh` | Formula metadata (the JSON API) |
| `ghcr.io` | Bottle manifests and the blob request |
| `pkg-containers.githubusercontent.com` | The blob itself: `ghcr.io` answers the blob request with a redirect here, and the install fails without it |

The list is the `HOSTS` constant in `src/brew_prefix.rs`. It has not been
measured on Linux yet (task group 7).

The rule is per sandbox, not per process. Any process in the sandbox can reach
these hosts, and `ghcr.io` serves every public container image, not only
Homebrew's bottles. A project that wants none of this sets
`[network] brew = false`. Then no `brew:network` rule is compiled, and
`brew install` exits 3, says the project turned brew's network off, and names
the key. `policy --render` and `why --host` show the rules and their origin.

## On macOS, a sandbox's trust bundle lacks roots the system keychain has

On macOS, when the provider names no CA bundle, devcroft rebuilds the
session's bundle (`SSL_CERT_FILE`, origin `trust-store`) from
`/etc/ssl/cert.pem` (`src/trust_store.rs`). That file is the bundle macOS
ships for LibreSSL, and it isn't the trust store Apple's own TLS uses. On
macOS 15.8.3 (arm64), measured on 2026-12-11, it held 123 certificates. It
had neither `SSL.com TLS ECC Root CA 2022` nor `AAA Certificate Services`.
`SystemRootCertificates.keychain` has the first.

As a result, a tool that verifies with OpenSSL against the session's bundle
can't reach a host whose chain ends at one of the missing roots.
`https://example.com` (Cloudflare, issued by SSL.com) failed this way with
curl 8.23.0 and OpenSSL 4.1.1 from a Homebrew bottle:
`unable to get local issuer certificate (20)`. `github.com` and
`formulae.brew.sh` passed. LibreSSL's `openssl verify` reports the same
error 20 for that chain and then prints `OK`, so the host's `/usr/bin/curl`
isn't evidence that the bundle is complete.

This gap predates the brew layer, and it affects closure tools too. The brew
layer only made it visible (`tests/brew_trust_bundle.rs` uses `github.com`
for that reason). Closing it means building the bundle from the keychain's
trust settings instead of `/etc/ssl/cert.pem`. That changes `trust_store`'s
inputs, so it needs its own change.

## brew: what the personal layer can't do yet (`add-brew-package-layer`, research build)

- **There's a window between link and verification.** zerobrew links a
  keg into the prefix's `bin` before the applet checks the keg's Mach-O
  files. Until the check fails and the rollback ends, another session of
  the same sandbox can see an executable whose signature doesn't match.
  macOS kills such a binary when it runs (exit 137). Installs and
  uninstalls are serialized by the applet's lock, but running programs
  don't take it.
- **Some formats are refused.** A Mach-O with no signature, or with a
  certificate signature, can't be re-signed without `codesign`. So an
  install whose relocation changes such a file is rolled back, and the
  error names the file. `install_name_tool` is a stub, so a relocation that
  doesn't fit in place fails the same way. Source builds, casks, taps,
  `upgrade` and services are refused before any download.
- **Every sandbox downloads separately.** Each prefix keeps its own blob
  cache and store under `.zerobrew/`. Nothing is shared between sandboxes.
  `up --recreate` wipes the prefix, so the next install downloads again.
- **Nothing is restored.** The layer is personal and non-reproducible.
  `devcroft status` lists what's installed, and `up --recreate` empties it.

## brew: a homebrew-core sample of 57 formulae (`add-brew-package-layer` 6.2, research build)

Measured on 2026-12-11 on macOS 15.8.3 (arm64), provider pixi, one
`brew install` per formula in one sandbox: ripgrep, fd, bat, fzf, jq, yq,
htop, tmux, wget, git, gh, tree, findutils, gnu-sed, gawk, grep, cmake,
ninja, pkgconf, autoconf, automake, libtool, python@3.13, node, go, ruby,
perl, gnupg, git-lfs, neovim, vim, zsh, fish, shellcheck, shfmt, sqlite,
postgresql@17, redis, lua, luajit, pandoc, hugo, btop, watch, gnu-tar,
p7zip, rsync, nmap, ncdu, direnv, starship, zoxide, eza, git-delta,
hyperfine, just and lazygit. With their dependencies, that's 121 bottles.

- **56 of 57 install.** The first run installed 51. Fixing the defects it
  found brought that to 56 (`docs/implementation-log.md`). python@3.13,
  ruby, go, redis, nmap and perl each ran afterwards. perl installed three
  times in a row once the hard-link fix was in.
- **postgresql@17 was refused** in this run: zerobrew doesn't support its
  post-install step `init_data_dir`. Since 2026-12-13 the applet runs that
  step itself (design D5). postgresql@17 now installs and `psql-17` runs,
  but on macOS no data directory is created, because PostgreSQL can't run
  in a macOS sandbox (see "PostgreSQL cannot start in a sandbox on macOS").
  mariadb 13.1.2 installs and initializes its data directory.
- **The Mach-O files in the 121 bottles:** 803 ad-hoc signed, 201
  linker-signed, 34 unsigned object files (`.o`, Go's `.syso`) and 97
  unsigned dSYM companions. A scan of the downloaded blobs found no
  certificate-signed file, no fat file and no unsigned executable, dylib
  or bundle. Object and dSYM files are never signed and never run, so the
  signer and the check skip them.
- **`install_name_tool`, `otool`, `xcrun` and `cc` were never called.** The
  stubs' log (`.zerobrew/stub-calls.log`) stayed empty. Every relocation fit
  in place with a 12-character prefix.

The refusal list is unchanged: certificate-signed and unsigned code,
relocations that don't fit in place, source builds, and unsupported
post-install steps.

## Trusted checkouts keep `.git` writable (`add-manifest-approval`)

In an **untrusted** checkout, `.git/config`, `.git/hooks/`,
`.git/config.worktree` (when `extensions.worktreeConfig = true`), a linked
worktree's `.git` pointer file, and workspace paths referenced by Git config
(`core.hooksPath`, `core.fsmonitor`, `core.sshCommand`, `core.pager`,
`filter.*.{clean,smudge,process}`) are protected read-only, and `.git` itself
cannot be renamed out of the way (measured on macOS 15.8.3 / Seatbelt,
`tests/manifest_approval.rs`; Linux mount-view run pending). Objects, refs and
the index stay writable so commits still work.

In a **trusted** checkout, `.git` remains writable through the `workspace`
grant, so code inside a trusted sandbox can modify `.git/config` or
`.git/hooks/`.

On macOS, Seatbelt enforces manifest and untrusted Git protections via
case-insensitive SBPL `(regex #"...")` rules covering `file-read*`,
`file-write*`, `file-link`, `file-clone`, and `process-exec*` (plus
`file-write-unlink` / `file-write-create` on `.devcroft` and `.git` entries),
so `DEVCROFT.TOML`, symlinks, hard links, clones, unlinks and renames are
denied while `devcroft.toml` remains listed in the directory.

## VM mode (opt-in): shared directories behave like macOS, and small files are slow

`devcroft up --vm` shares the project, the sandbox's HOME and its scratch
directory into the Linux guest through virtio-fs, at their host paths
(`align-vm-runtime-with-native`). Measured on macOS ARM64 on 2026-11-29
(`experiments/microvm/results/macos-arm64-virtiofs-share-qualification.json`,
three runs each):

- **Many small files are slow.** Creating and reading 2,048 small files took
  2.05 s in the share against 0.023 s in the guest's own tmpfs, about 89 times
  slower. A real build is close: xxHash 0.8.3 built in 1.59 s in the share and
  1.34 s in tmpfs. Workloads that create many small files in the project
  (`node_modules`, large Cargo `target` trees) pay the difference; pointing
  their output at `$TMPDIR` avoids it.
- **Names are case-insensitive**, because the host's APFS volume is. In the
  guest, writing `case.txt` overwrote `Case.txt`. A native macOS sandbox behaves
  the same way; a Linux machine would keep both files.
- **Host changes are not reported to guest watchers.** An `inotifyd` in the
  guest saw nothing when the host created a file in the project, so file
  watchers and hot reload inside the VM miss edits made on the host. Edits made
  inside the guest are visible on the host at once.
- **Ownership is mapped.** Guest processes see every shared file as owned by
  root; on the host the files belong to the user who ran `devcroft`. Modes set
  in the guest (`chmod 750`) reach the host.
- **Data the guest wrote reached the host when the helper was killed.** With the
  helper killed by `SIGKILL` in the middle of a write loop, a synced file was
  intact and every appended line already written was on the host, whole and in
  order. One sample; host power loss is not covered.

The share uses libkrun's `LinuxSimplified` permission semantics. The other
macOS mode, `LinuxSimplifiedFixedOwner`, keeps an attribute cache, and with it
a guest read a file the host had just rewritten at its old, shorter size.
