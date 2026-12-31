# Decisions: what devcroft does not do, and why

This document is the reference for every "why doesn't devcroft support X"
question. It is deliberately written to be falsifiable: each rejection
states the specific property that fails, not a preference. If a rejection's
stated reason stops being true — upstream changes, new mechanism — the
decision should be revisited, not defended.

Three categories:

- **Rejected by design** — supporting it would contradict what devcroft is.
- **Covered differently** — looks missing, is actually solved elsewhere.
- **Known gaps** — containers are genuinely better here today.

---

## 1. Environment providers

### The qualification test

A provider qualifies if it satisfies all six:

1. **Declarative manifest** — the environment is defined in a file, not
   accumulated by imperative commands.
2. **Restorable lockfile** — exact versions can be *reinstalled* from it,
   not merely recorded.
3. **Immutable-capable shared store** — packages can be materialized once
   and exposed read-only to many sandboxes without a write grant.
4. **Capturable activation** — the resolved environment can be extracted
   host-side at `up` (env-diff or equivalent) **without executing
   project code**. The second half was always what this meant and was
   never written down, which is how two shipped providers came to
   violate it unnoticed (`fix-provisioning-hooks`).

   Provisioning runs before any restriction exists, with the invoking
   user's own network and filesystem access. A provider's activation
   hook — flox's `[hook].on-activate`, a nix devShell's `shellHook`,
   devbox's `shell.init_hook` — is project code, so running it during
   provisioning voids the reason that phase is trusted at all.

   Measured, and the pattern is consistent: every provider offers a
   "run a command inside the activated shell" entry point, and every
   one of those runs the hook. Most also offer a "hand me the
   environment" entry point that does not.

   | provider | runs the hook | does not |
   |---|---|---|
   | nix | `nix develop --command` | `nix print-dev-env --json` |
   | devbox | `devbox run` | `devbox shellenv` |
   | flox | `flox activate -- <cmd>` | *none found* |

   A provider with no hook-free entry point does not fail this
   criterion outright — flox is devcroft's default and `on-activate` is
   idiomatic — but the gap must be **detected and reported at `up`**,
   never left silent. Note the near-miss: plain `nix print-dev-env`
   looks like a fix and is not, since the script it emits ends with
   `eval "${shellHook:-}"`.
5. **Completeness** — the provider can describe the whole environment, not
   one ecosystem's slice of it. A provider that covers language runtimes
   but leaves the C toolchain, linker, or system libraries to the host has
   smuggled `host` passthrough back in under another name.
6. **Verifiable preconditions** — whatever the provider requires in order
   to deliver its tier must be checkable at `up`, cheaply. A provider
   whose requirements can only be discovered mid-build produces failures
   the user will attribute to devcroft.

Providers are further sorted into guarantee tiers:

- **closure** — identical behavior, transitive (Nix-based: flox, devbox,
  nix flakes, devenv). The store hashes the entire dependency graph
  including libc.
- **artifact** — identical downloaded artifacts, host-linked runtime
  (mise, pixi, hermit). Integrity of what was fetched is guaranteed;
  behavior still depends on host libraries.

The tier is always visible in `status` and once at `up`. devcroft does not
market two different guarantees under one word.

**An artifact-tier provider must declare its host library grants**
(`own-policy-baseline`, implemented). devcroft's baseline grants no host
library paths — measured against the finished implementation: a full
Rust build from a flox closure (`samples/flox-clap-sample`) needs only
the project root, `/tmp`, and `/nix/store` (via the provider's own
grant), and a full Go build from a nix closure
(`samples/nix-go-sample`) needs the same two beyond its own store root;
neither needs anything from `/lib`, `/usr/lib`, or `/usr/bin`, and both
verified live that the corresponding host toolchain (`/usr/bin/gcc`,
`/usr/bin/git`) is denied. A provider whose runtime links against host
libraries therefore cannot inherit that access; it declares the paths
it needs as provider grants, which compile with a `provider:<name>`
origin and appear in `policy --render`.

This is the point of the rule rather than a side effect: the difference
between a self-contained closure and a host-linked runtime stops being a
tier name in this document and becomes a visible difference in the
compiled policy. Two sandboxes can be compared instead of described.

It also means host passthrough returns for such providers, which is what
the `host`/`none` entry below rejects. The distinction: there it is the
whole product contradicting itself with nothing declared; here it is a
named, attributed, rendered grant, governed by the existing rule that
provider resolution must not widen the policy. If that distinction
proves too fine in practice, the honest response is to reject the tier
outright, and this paragraph is where that argument reopens.

### Decided: the guarantee is the closure tier; the seam stays generic

The question "should devcroft restrict itself to nix-based providers and
optimize for that?" hides two questions with different answers, and this
entry records both so the argument does not have to be re-derived.

**The `Provider` seam stays provider-agnostic — because restricting it
would delete almost nothing.** Verified against the code rather than
assumed: the only nix-aware line in shared provider machinery is
`capture::store_grants` looking for `/nix/store` in the activated
`PATH`. Everything downstream — `Resolution`, policy compilation, the
hardened tier's bind mounts, `meta.json` — consumes opaque path lists.
The seam's genericity has now been exercised by three providers with
three different activation mechanisms (flox, nix flakes, devbox) at
near-zero marginal cost. Hard-coding nix into it would be a
falsifiable-sounding decision that in fact changes nothing measurable.

**The product guarantee is the closure tier.** This is where the
commitment lives, and it is grounded in a measurement, not a
preference: a full build from a closure needs the project root, `/tmp`,
and the store — zero host library grants, host toolchain denied
(`own-policy-baseline`, verified live for both flox and nix closures).
An artifact-tier provider structurally cannot make that claim; its
runtime links against whichever libc each host happens to have, which
degrades reproducibility and widens the policy in the same stroke.

Two consequences, stated so they can be checked later:

- **nix-specific optimizations land as closure-tier features, not as a
  reason to close the door.** The concrete candidates — narrowing store
  grants from the store root to the resolved closure's exact paths (so
  two sandboxes stop seeing each other's toolchains), pinning resolved
  closures as GC roots so `nix-collect-garbage` cannot break a live
  sandbox, store integrity verification at `up` — all work without
  rejecting the artifact tier. Nearly the entire benefit of
  "optimizing for nix" is available without the restriction, which is
  why the restriction is not taken.
- **The artifact tier is not rejected; its bar is raised from
  "qualifies" to "re-qualifies under demonstrated demand".** mise still
  passes the six criteria on paper, and the removed
  `add-mise-provider` sketch (mandatory `mise.lock`, devcroft-owned
  append-only store, declared host grants rendered with a
  `provider:mise` origin) remains the shape an implementation would
  take. What changed is the burden of proof, informed by what
  qualifying devbox actually cost: every provider requires per-entry-
  point measurement (which commands run hooks, what leaks from global
  state, how self-contained the result is), and nix-based providers
  amortize criteria 3 and 5 across a shared store model while each
  artifact provider is a new store design to qualify from scratch.
  "The third provider is free" was true because it was the third *nix*
  provider.

  **That bar has since been met twice, for mise and for pixi**
  (`add-mise-provider`, `add-pixi-provider`, 2026-11). The owner asked for
  both, and each re-qualified by measurement rather than on paper. Each did
  so for a narrow profile, not for the tool as a whole. See "Built: mise"
  and "Built: pixi" below.

**Revisit if** either input changes: real demand for an artifact
provider materializes (at which point the rendered-grants distinction
above gets its practical test), or the nix monoculture cost bites —
upstream churn in flakes, the daemon, or store semantics now hits every
provider devcroft ships simultaneously, and that concentration risk is
accepted here, not denied.

### Built: devenv (fourth provider, closure tier)

**Property that fails:** none. devenv passes all six criteria, and the one
that was open — criterion 4, capturable activation *without executing
project code* — was measured rather than assumed, against devenv 2.2.2.

devenv is closure tier by construction: it builds on Nix, so criteria 3
and 5 are answered by the same shared store model flox, nix flakes and
devbox use. The "third provider is free" amortization applied again — it
is the fourth *nix* provider rather than the first of a new kind.

**The measurement, because it is what qualified devenv and it corrected
this entry's own expectation.** `enterShell` is project code, so the
question was which entry point hands back an environment without running
it. Sentinel method, clean canonical baseline:

| entry point | runs `enterShell` |
|---|---|
| `devenv build shell` | no |
| `devenv eval <attr>` | no |
| `devenv info` | no |
| `devenv direnv-export` | **yes**, once |
| `devenv shell -- <cmd>` | **yes**, twice |

devcroft captures through `devenv build shell` and reads the hook itself
through `devenv eval enterShell` — both hook-free — then runs the hook
**inside** the sandbox. devenv is the only provider where that split
exists upstream: flox needed a derived, hook-free copy of the environment
devcroft builds itself, and nix and devbox have no captured hook at all.

**Two things the measurement found that the proposal had assumed away**,
recorded because a qualification argument that hides its corrections is
not falsifiable:

- The hook-free route returns the environment of the derivation that
  *builds* the shell, not the one a developer gets — 103 keys against 69,
  including `HOME=/homeless-shelter`, `SSL_CERT_FILE=/no-cert-file.crt`
  and temp directories inside a Nix build tree. devcroft filters them;
  injecting them would produce a sandbox with no home and no TLS, failing
  in ways that read as devcroft bugs.
- `devenv build shell` on a project with no `devenv.lock` **writes one**.
  So the lockfile precondition is checked before capture, not only after:
  without it the first `up` of an unlocked project would choose input
  revisions at `up`.

**Services: built, and the measurement that decided it.** The open
question was where the declarations come from — flox qualified because
it has a documented `[services]` schema in its own manifest, and
`add-flox-services` refused flox's *generated* `service-config.yaml` on
the ground that a generated file is not a contract. Measured for devenv:
`devenv eval processes` returns every declared process as normalized
JSON and runs `enterShell` **zero** times, and the declarations come
from `processes.<name>.exec`, a documented option in `devenv.nix`. Same
bar flox met. Built in `add-devenv-services`.

What devcroft carries: the command, environment, working directory,
restart policy, shutdown signal and grace, and ordering — the last only
in the `devenv:processes:<name>` spelling. What it refuses by name:
`ready`, `watch`, `proxy`, `ports`, `listen`, `linux.capabilities`,
`start.enable = false`, and devenv's `process-compose` passthrough. A
refused field fails `up` naming the process and the field; nothing is
dropped silently.

**The ordering refusal is the one worth knowing.** devenv's
`before`/`after` are edges in its *task* graph, not process references,
and devenv validates neither: `after = [ "web" ]` evaluates fine and
creates no edge at all. devcroft refuses that spelling rather than
treating it as a dependency, because honouring it would order a service
devenv does not — the same project behaving differently under the two
tools, with devcroft the more featureful of the pair.

### Built, against the argument: devbox services

**Property that fails:** none. This entry has been rewritten twice, and
both rewrites are kept in outline because the reasoning is the useful
part.

**First it was a rejection with a misranked reason** — three measured
findings, the third (`devbox services ls` executes `shell.init_hook`)
called decisive. That measurement holds, but it rules out one route, not
every route: `devbox install` alone, zero hook executions, writes the
plugin configs, and reading a file executes nothing.

**Then it was a judgement, and the judgement was overruled.** What
remained after the correction was an argument about what counts as a
declaration: `devbox.json` has no service schema, so what those generated
files hold is the *plugin author's* definition. Someone writing
`"packages": ["postgresql"]` has not described a service. Every other
provider devcroft reads declarations from is reading something the
project wrote or evaluated.

The project owner decided to build them anyway, and that decision stands
on its own: a user who adds `postgresql` almost certainly wants a
postgres running, and calling the plugin's definition "not the project's"
is true about authorship without being true about intent. The argument is
kept here rather than deleted, because a decision made against a stated
objection is worth being able to re-read.

**What it cost, measured rather than estimated:**

- **Two crates.** `serde_norway` adds +2 to devcroft's 288-crate tree —
  `serde_yaml` also +2 but is archived upstream, and `yaml-rust2` costs
  +4 because it shares none of serde's dependencies. That is a different
  order from the 141 and 116 this file objects to elsewhere; the
  objection here is that the dependency is *new*, not that it is large.
- **Nothing else.** Surveyed across `postgresql`, `redis`, `nginx`,
  `mysql`, `valkey` and `caddy`: every field they use —`command`,
  `is_daemon`, `shutdown.command`, `availability.restart`,
  `max_restarts`, `readiness_probe.exec` — already translates. Readiness
  was the one gap, and `add-service-readiness` closed it.

**The finding that changed the implementation**: `.devbox/virtenv/` is
stale cache, not a manifest. Removing a package leaves its plugin
directory *and its config* behind, so a naive listing would keep starting
a postgres the project had removed. The declared package set decides
instead, and a config without a declared package is skipped — not
refused, since it is leftover cache rather than a declaration devcroft
failed to understand.

Reading never goes through `devbox services ls`. A full `up` on a
`postgresql` project runs the project's `init_hook` zero times,
sentinel-measured.

Because a user cannot see where such a service comes from by reading
their own project, that is documented where they will look:
[samples/devbox-services-sample](../samples/devbox-services-sample/)
traces its postgres from `devbox.json` to the plugin's generated
`process-compose.yaml`.

**A limit this ran into, which turned out not to be structural after
all** — recorded as structural first, and corrected here.
Measured end to end with the `mysql` plugin (mariadb) plus a Go client:
the declarations translate correctly, the supervisor comes up, and both
`mariadb` and `mariadb_logs` are supervised with the plugin's own restart
policy and shutdown command. They then fail, visibly — `service mariadb:
failed (exit 1)`.

The cause is the plugin's `setup_db.sh`, which runs `mysql_install_db`
when the data directory is absent. It is invoked from the project's
`init_hook`, and `devbox shellenv --pure` — the route devcroft captures
through — mentions it **zero** times, by design. So the datadir is never
initialized and `mariadbd` has nothing to start against.

The first reading of that was: `shellenv --pure` is what makes devbox
pass criterion 4 *and* what omits the setup its own services need, so
devcroft can neither run the hook at provisioning nor know which part of
it is setup. That reading was wrong, and the way out is the one flox
forced into existence.

**`devbox shellenv --init-hook` emits the hook as data.** It appends a
`source` line naming `.devbox/gen/scripts/.hooks.sh` and runs nothing —
measured, zero executions against a sentinel — and that file holds both
the plugin's setup invocation and the project's own `init_hook`. So
devcroft captures it at `up` and runs it **inside** the sandbox after
restriction, exactly as it does for flox's `[hook].on-activate` and
devenv's `enterShell`. Verified in the keeper log:
`[hook activation] $ bash ".../virtenv/mysql/setup_db.sh"`.

**Two things still stop mariadb specifically, and neither is the one
above:**

1. **Services start before the activation hook runs.** Observed in the
   keeper log: `services started session=1` precedes the hook's spawn.
   For flox and devenv this never showed, because their services did not
   depend on what the hook does. For a database whose data directory the
   hook creates, it is fatal regardless of whether the hook succeeds.
   This is devcroft's ordering to fix, and it is not fixed.
2. **`mysql_install_db` wants hostname resolution**, which
   `network.default = "deny"` denies — *"Neither host … nor 'localhost'
   could be looked up"*. That is the sandbox working as designed; the
   script itself suggests `--force` as the way past it.

Also measured, correcting the survey above: the **`mysql80` plugin
declares `depends_on`**, which this implementation refuses by name. The
six plugins surveyed when this was written did not, and the conclusion
drawn from them — that the vocabulary was fully covered — was too
confident. The refusal path is load-bearing today, not a guard against
hypothetical future plugins.

### Built: mise (sixth provider, artifact tier, confined materialization)

**Property that fails:** criterion 3 for closure purposes. Tools are prebuilt
or built from locked recipes and link against the host's libc, so the
guarantee is the artifact tier (with per-tool `pin: bytes` vs `pin: version`
reported by `up`, `status` and `policy --render`). Every host file a tool needs
is a rendered grant with origin `provider:mise`. None is inherited from the
baseline.

**How `add-confined-materialization` lifted the initial `http:`-only limit:**
Group 0 of `add-mise-provider` originally kept core backends (`node`, `go`,
`python`), `aqua:`, `github:`, `conda:`, `npm:`, `cargo:` and `postinstall`
refused because `mise install` ran on the host and executed downloaded binaries
(`openspec/changes/add-mise-provider/evidence/`). Under `ADAPTER = "mise-confined-2"`,
devcroft now runs both `mise install --locked` and `mise env --json` inside the
confined `__materialize` sandbox (`policy.for_materialization()`): it can write
only the object being built, reaches only the lock's and backend's HTTPS hosts
with empty `HOME`, reads no caller credentials, and never exposes downloaded
executables outside the boundary. All backends, bare registry names, verified
lock sidecars (`.mise/locks`), `postinstall` and safe `install_env` options are
admitted; tools whose lock omits a target URL/checksum are pinned as
`pin: version` with a single `up` warning. x64 and musl remain refused pending
their runtime qualification rows.

**What devcroft still keeps confined or excluded:**
- Host-side `mise` runs only `--version`. `mise` is handed a derived `[tools]`
  definition beside byte copies of `mise.lock` and verified sidecars; every
  other project configuration location (`conf.d`, `.tool-versions`, local
  overrides), `[hooks]`, `[plugins]`, aliases, unsafe `install_env`
  (credentials, TLS overrides, external host paths) and non-allowed
  `[settings]` keys are refused by name.
- `[env]` never reaches mise. devcroft renders the admitted directives into
  an activation script that runs in confined provisioning, anchored at the
  project root. Every other template or directive is refused.
- Objects are immutable, read-only once sealed (`artifacts::seal`), shared by
  recipe and referenced by each sandbox's `Meta`. `rm` reclaims unreferenced
  objects under a store lock held shared by every `up`.
- The shell is the environment's, or devcroft's runtime shell
  (`add-own-userland` / `embed-brush-runtime`); the host's `/bin/sh` and
  `/usr/bin` are never granted (`tests/mise_provider_e2e.rs`), and
  `mise::diagnose` reflects that contract.
- A brokered host for `mise` is refused by name: `mise` does not send the
  proxy's session token header on plain archive downloads.

**Revisit** target restrictions when x64/musl qualification rows pass, and
revisit brokered `mise` downloads once `mise` supports token-authenticated
mirror endpoints consistently across backends.

### Built: pixi (seventh provider, artifact tier, confined materialization)

**Property that fails:** criterion 3 for closure purposes, as for mise.
Packages link against the host's loader and libc, so the guarantee is the
artifact tier (per-package `pin: bytes` vs `pin: version` for in-tree/VCS PyPI
dependencies), and every host file is a rendered `provider:pixi` grant (plus
opt-in `host:macos-sdk (no-exec)` when `[env.pixi] macos_sdk` is enabled on
macOS).

**What Group 0 measured and how `add-confined-materialization` expanded it**
(`add-pixi-provider`, pixi 0.84.2, osx-arm64 and linux-aarch64,
`openspec/changes/add-pixi-provider/evidence/`):

- **Inert activation, confined install (`ADAPTER = "pixi-confined-1"`).**
  Host-side `pixi` runs only `--version`. Both `pixi install --locked` and
  text `pixi shell-hook` run inside the confined `__materialize` sandbox with
  macOS keychain services denied and an empty `HOME`. Confined execution
  admitted Conda `run-post-link-scripts`, hashed HTTPS PyPI wheels and sdists,
  `git+https` VCS packages, in-tree/editable dependencies and the default
  `pixi init --format pyproject` layout (projects with in-tree dependencies
  key the object to the canonical project root and mount its top-level entries
  into staging only for the build).
- **Any HTTPS channel and brokered Conda channels.** With macOS keychain
  access denied inside `__materialize` (`KeychainDenial::All`), the two-host
  Conda allowlist was lifted: any HTTPS Conda or PyPI host without userinfo or
  fragments is admitted, and Conda channels needing `[[credentials.broker]]`
  (`header = "authorization"`, no placeholder) route through `mirrors` and
  rattler's auth file via `nono-proxy`. Brokered PyPI indices stay refused by
  name until measured.
- **Pixi composes activation in an order nobody would guess.** A
  target-level activation *replaces* the plain one. So devcroft keeps the
  scripts in the staged manifest and rewrites one path prefix rather than
  reimplementing the composition. Pixi drops a missing script from the text,
  so the staging copy carries a placeholder for each script that exists.
- **Completeness was tested, not claimed.** numpy runs, a Go build and
  pyproject editable layouts pass with host `cc`, `gcc`, `ld` and `git` refused
  (`tests/pixi_provider_e2e.rs`); macOS native links can additionally opt into
  `[env.pixi] macos_sdk` (`add-pixi-macos-sdkroot`).
- **tk's needs are warned about, not granted.** Every conda-forge Python
  brings tk, whose `wish` needs `libX11` on Linux. It is named in one warning
  and not granted (owner, 2026-11-22), rather than refusing every Python
  environment. On macOS the frameworks it needs are already in the baseline
  (`/System/Library`), so there is nothing to warn about.

**Revisit** target restrictions when x64/musl qualification rows pass, and
brokered PyPI indices when pip/uv auth routing under confined materialization
is measured.

### Rejected: `host` / `none` passthrough

**Property that fails:** none — it does not even attempt reproducibility.

devcroft's identity is reproducible environments. A passthrough provider is
not a convenience, it is the product contradicting itself: the toolchain
would come from the host, so the same manifest would produce different
environments on different machines, and the shared-store density argument
would not apply.

The cases this would serve (a foreign repo, bootstrapping a project without
an environment yet) are correctly solved by `flox init`, not by a degraded
mode. `up` failing with a `flox init` hint is the right answer.

### Rejected: the host's binary, "just for agents"

**Properties that fail:** 2 (restorable lockfile) and 5 (completeness), the
same as passthrough, because it is passthrough for one binary.

The shortcut is always the same proposal: the user already has `claude` (or
`codex`, or `agy`) on the host, so grant that one file read+exec and put
it on the sandbox's `PATH`. It fails on what the binary is, not on how it is
granted. A host-installed agent is host-linked — against the host's libc, or
a host `node`, or a vendor-managed directory that updates itself — so the
sandbox's behaviour starts to depend on what that machine happened to
install last, which no manifest records and no lockfile restores. The
narrowness of the grant does not change that. It also does not stay narrow:
the binary's own runtime has to come in after it, which is how one file
becomes a host toolchain.

It also needs no special case to be wrong, because devcroft has shipped it
once by accident and measured the result. The keeper's own binary has to be
executable inside the sandbox it confines, and until 2026-11-03 that grant
was the binary's **directory**: after a `cargo install`, every tool in
`~/.cargo/bin` ran inside every sandbox (measured with a sibling binary;
`tests/sandbox_attention.rs` now asserts it does not). Nobody asked for
those tools. They came in because "just this one thing from the host" was
the unit of the grant, and a directory of host binaries is what the host
put beside it.

What to do instead, all from `add-agent-workload`:

- **The user's tooling layer**: the agent from a closure-tier environment
  of the user's own (`~/.config/devcroft/config.toml`, `[tools]`), pinned
  by its lock, on `PATH` after the project's. This is the answer for "my
  agent, in every project", and it costs one manifest the user already
  knows how to write.
- **The project's own environment**, for a team that wants one agent for
  everyone (what the `devenv-<agent>-sample`s do).
- **The vendor's installer in `[hooks] post_create`**, into the sandbox's
  own `HOME`: works this afternoon, is artifact tier at best, and is
  documented as exactly that.

Revisit if an agent ships as a single static binary with a published
checksum, pinned somewhere devcroft can verify. That would be a different
artifact, not this shortcut.

### Decided: shell and userland are devcroft's dependency, pinned by the project

**Property that fails without it:** 5 (completeness), for a reason no
provider can fix by itself. No real flox, devenv, mise or pixi manifest
declares `ls`, `cat` or `env`, because under the provider's own activation the
host's `PATH` still resolves them. `own-policy-baseline` removed host access
without replacing it, so a minimal flox sandbox had none of 24 basic utilities
(measured 2026-11-22). The shell was the first case of this, and its rule
("devcroft's shell is devcroft's dependency, not the project's") is the one
extended here.

What `add-own-userland` decided (owner, 2026-11-22):

- **devcroft carries a runtime**: the uutils coreutils floor, linked into the
  `devcroft` binary and dispatched on `argv[0]`, one process per call. Not a
  second installed binary (the `spike` lesson: `cargo install` would put a
  generic name on the user's `PATH`), and not in-process (the utilities call
  `exit` and own their signals).
- **The project pins it**: `[runtime] generation = N`. A generation names
  the runtime's behaviour, not the devcroft release, and a binary refuses a
  project pinned to another generation, at layer `config`. An unpinned
  project gets the binary's generation and the line that pins it. Report
  without a pin was rejected: a project's closure shell is already pinned by
  its lock, and an unpinned runtime would be weaker than that.
- **The project wins**: the sandbox's `PATH` is the environment's, then the
  shell's directory, then the runtime, then nothing from the host. A project
  that declares GNU coreutils runs GNU.
- **An absolute path resolves as its name does** (rule B). In a nix sandbox
  `/bin/ls` is the closure's GNU `ls`, not the runtime's, so one sandbox
  never runs two implementations of one name.
- **No native mode in a standard build.** Native mode was a declared
  exception for a provider that cannot work any other way and states why.
  swift was the only one: Xcode's `xcrun` runs `sh -c` and reads
  `/var/select/sh`, and Apple-signed binaries strip `DYLD_*`, so a
  half-native toolchain is not possible. That is why it is out of the
  standard build (the following swift entry). A manifest cannot reproduce
  native mode one file at a time: granting `/usr/bin/grep` to a sandbox is
  refused.
- **Until the runtime has a shell**, an environment without one gets the
  host's from one common layer, never from a provider's private copy, and
  it is recorded `host:` and warned about.

**Revisit if** refusing a generation mismatch proves too strict in practice
(the recorded alternative is a content-addressed runtime artifact separate
from the binary), or if the closure-tier providers start supplying a
userland by default, which would make the runtime a fallback nobody meets.

### Rejected: asdf, proto

**Property that fails:** 2 (restorable lockfile), partially.

These are mise's class without mise's lockfile maturity. mise supersedes
asdf and supports its plugin ecosystem; proto is comparable but lacks the
`locked`-mode enforcement and provenance verification that qualified mise
for the artifact tier. Adding either would mean a third-rate version of a
tier devcroft already serves.

Revisit if either ships a lockfile with pre-resolved URLs, checksums, and a
strict mode that forbids resolution at install time.

### Rejected: rustup (and single-ecosystem toolchain managers generally)

**Properties that fail:** 5 (completeness) and 6 (verifiable
preconditions).

rustup is the most tempting rejection in this document, because the
on-ramp is genuinely better than any qualifying provider: it is already
installed on every Rust developer's machine, and `rust-toolchain.toml` is
already committed in most repositories. It also passes criteria 1-4
cleanly — pinned channels are restorable, `~/.rustup/toolchains/<version>`
directories are additive and never modified in place (so the
devcroft-owned, append-only store model applies), and activation is just
a PATH entry.

It fails on what it deliberately does not cover:

- **rustup never produces a complete build environment.** On Linux, rustc
  invokes `cc` to link, and needs libc plus its headers. Leaving the C
  toolchain to the host is rustup's design decision, not an oversight. A
  rustup provider would therefore require every sandbox to read the host's
  C toolchain — `host` passthrough wearing a different hat, with
  reproducibility depending on whichever gcc each machine happens to have.
- **The escape hatch does not hold.** A musl target with self-contained
  linking (rustup ships musl's `libc.a` in the target) plus `rust-lld` can
  build without any host `cc`. But proc macros compile for the *host*
  target, and `serde_derive`, `thiserror`, and `tokio-macros` are proc
  macros — so nearly every real project needs the host toolchain anyway.
- **The precondition is unverifiable, which is the decisive point.**
  Compare with mise: "a `mise.lock` covering this platform exists" is
  checked in milliseconds at `up`, and failure is immediate and legible.
  The rustup equivalent is "this project will never need a C toolchain",
  which cannot be determined without resolving the full dependency tree
  and inspecting every `build.rs` — and not reliably even then. The
  failure would surface eight minutes into a build as `linker cc not
  found` buried in rustc output, and users would blame devcroft. A mode
  that works until it abruptly does not, with no warning at `up`, is worse
  than a mode that does not exist.

**What Rust users should get instead:** `devcroft init` detects
`rust-toolchain.toml` and generates a flox manifest honoring the pinned
channel (via fenix or rust-overlay) alongside a C toolchain. The familiar
file stays; the closure guarantee is preserved; nothing extra is written
by hand.

The same reasoning applies to any single-ecosystem toolchain manager —
nvm, pyenv, rbenv, sdkman, ghcup. mise qualifies where they do not
precisely because it spans ecosystems and can deliver utilities too.

### Excluded from standard builds: swift (Xcode / Command Line Tools)

**Properties that fail:** 3 (immutable-capable shared store), and the
standard runtime's rule that a sandbox never runs the host's shell or
userland.

**Status (`exclude-swift-from-standard-build`):** the provider compiles only
behind the non-default `research-swift-provider` feature. A standard build,
which every release and `cargo install devcroft` is, refuses
`provider = "swift"` at layer `config` (exit code 2) and names nix and flox
for a portable Swift package. It never falls back to another provider, and
`init` never writes `swift`. The provider was first shipped by owner
decision; it is excluded because granting the Xcode or Command Line Tools
tree makes its `usr/bin` executable inside the sandbox, so one binary would
carry two incompatible promises. The analysis that follows is the record of
that provider, kept for research and for a future Swift profile that meets
the rule.

**Read the name carefully: this provider resolves a *toolchain*, not a
package manager.** It is backed by Xcode or the Command Line Tools, and
that distinction decides every verdict below. An earlier draft of this
entry treated it as a SwiftPM provider and got two criteria wrong in
opposite directions — worth recording, because the SwiftPM framing is the
one that suggests itself first.

| # | Criterion | Verdict |
|---|---|---|
| 1 | Declarative manifest | Pass, with a caveat — `Package.swift` is a file, but it is *executable Swift*. devcroft never opens it; see 4. |
| 2 | Restorable lockfile | Pass — `Package.resolved` pins revisions by commit SHA. |
| 3 | Immutable-capable shared store | **Fail** — see below. |
| 4 | Capturable activation without executing project code | **Pass, and the cleanest of any provider** — see below. |
| 5 | Completeness | Pass, unusually well — the CLT tree ships clang, the linker, the macOS SDK, system headers and the Swift runtime. It is *the* C toolchain on macOS, not one ecosystem's slice. Weakness: pinned by whatever the host installed, not by hash. |
| 6 | Verifiable preconditions | Pass — `xcode-select -p`, `xcrun --show-sdk-path` and `swift -print-target-info` are all cheap and checkable at `up`. |

**Criterion 4 passes because devcroft does less, not because SwiftPM
offers more.** SwiftPM has no hook-free entry point: `swift package
dump-package` looks like nix's `print-dev-env --json` and is not — it
compiles and runs `Package.swift`, measured with a manifest carrying a
side effect. Unlike flox there is nothing to strip, because
`Package.swift` *is* the manifest.

And the sandbox SwiftPM applies to that evaluation does not help where it
matters. Probed from inside a manifest: reads of `~/.ssh` and
`/etc/passwd` **allowed**, exec **allowed**, writes and network denied. It
is a write-and-network sandbox, not a read or exec sandbox.

So devcroft does not evaluate the manifest at all. It resolves
`DEVELOPER_DIR`, `SDKROOT` and the toolchain's `PATH` entry from
`xcode-select` and `xcrun` — no project file is opened — and dependency
resolution happens *inside* the sandbox at `swift build` time, confined by
the policy the project declared. That is a stronger criterion-4 position
than any other provider has: not "a hook-free entry point was found", but
"no project file is read".

**Criterion 3 is what it pays.** SwiftPM has no content-addressed shared
store, so each sandbox resolves and builds its own `.build/checkouts`.
"Eight sandboxes cost one build" — the closure tier's headline property —
is false here: eight Swift sandboxes cost eight fetches and eight builds.
Published in `docs/known-gaps.md` rather than buried.

**The tier is `artifact`, and it is visible in the linkage**: a trivial
SwiftPM executable links `/usr/lib/libSystem.B.dylib`,
`/usr/lib/libc++.1.dylib` and `/usr/lib/swift/libswiftCore.dylib` — host
libraries, which per `own-policy-baseline` the baseline grants none of, so
this provider declares them as `provider:swift` grants.

**Scoped twice, because a failing-the-test provider is only justified
where the alternative is nothing:**

- **macOS only.** Swift exists on Linux; an Xcode-backed provider does
  not, so `provider = "swift"` fails closed off macOS rather than silently
  resolving a different toolchain under the same name.
- **Advised away from projects a closure could serve.** A portable Swift
  package builds fine from nix or flox, where it gets the closure tier
  and a shared store. `up` honours an explicit `provider = "swift"` and
  prints one warning for such a package naming the alternative; a
  manifest that sets `[env] require_native_apple_evidence = true` gets a
  refusal instead. Evidence is positive: an Apple framework named in
  `Package.swift`, an unguarded import of an Apple-only module, or an
  Apple project artifact (`Info.plist`, entitlements, `.xcodeproj`, an
  asset catalog). The third concerns the *deliverable* — a Mac app whose
  Swift is entirely `Foundation` still cannot be produced by a Linux
  closure.

Three traps in that evidence, all measured, each of which would have made
the gate useless:

- **`platforms: [.macOS(...)]` is not evidence.** It sets minimum versions
  for Apple platforms and SwiftPM ignores it on Linux, so portable packages
  declare it freely.
- **`Foundation` and `Dispatch` are not Apple-only.** Both ship on Linux
  via swift-corelibs; counting them qualifies every Swift package.
- **A guarded import is not evidence.** `#if canImport(AppKit)` marks a
  *portable* package with an Apple branch — exactly the closure tier's case.

**The scan is a heuristic, and that is why it advises rather than
gates — reversed on review from the first cut, which refused.** As a
gate it had four defects: it cannot prove nix or flox can actually build
the project; it misses an Apple-native project with an unusual layout;
it accepts a project on the strength of a residual `Info.plist`; and it
turns the manifest's declared choice into an inference that goes false
as the project evolves. As advice it keeps what was good about it — a
wrong warning costs a sentence, and `init` still ranks swift below every
closure provider on the same scan — and a project that wants the
inference to bind says so in its committed file.

**What the tier costs, measured on Xcode 26 rather than argued, and
carried by the provider rather than the manifest.** `swift build` inside
a devcroft sandbox needed, in order of discovery: SwiftPM's own Seatbelt
turned off (`--disable-sandbox` — Seatbelt does not nest, and devcroft's
is the outer and stricter profile); its package cache moved
(`--cache-path`, since `~` comes from the password database, not
`$HOME`); clang's module cache and `xcrun`'s lookup cache pointed inside
the project (`CLANG_MODULE_CACHE_PATH`, `xcrun_db` — the latter read out
of `libxcrun`'s strings); and, under Xcode, read access to the app
bundle's `Contents`, the license record, `/Library/Apple`, and the
680-byte firmlink table FSEvents reads, without which `xcodebuild`
segfaults. The two flags have no environment lever, so the provider
writes a twelve-line `swift` shim first on `PATH` and `up` says so;
everything else is a variable or a `provider:swift` grant in `policy
--render`. The host's `/usr/bin` is granted deliberately: this tier has
no closure to supply `grep` or `python3`, and with execute following the
read grant every host binary there runs inside — the tier's definition,
one directory over. The sample's manifest grants the project root and
nothing else.

### Rejected: Homebrew

**Properties that fail:** 2, 3, and the per-project environment concept.

Homebrew looks closer than it is — `Brewfile` is declarative and
`Brewfile.lock.json` exists — so the reasoning has to be precise:

- **The lockfile is descriptive, not prescriptive.** It records what was
  installed; it cannot reinstall those versions. Formulae track latest,
  versioned formulae are major-granular (`node@20`), and pinning
  homebrew/core to a git commit is unsupported and fragile. A lockfile you
  cannot restore from is a journal.
- **There is no per-project environment.** Everything installs into one
  global prefix with symlinks in `bin/`. Every sandbox would see the same
  package set; "project A's environment" cannot exist, so there is nothing
  to compile into a per-sandbox policy.
- **Bottles are prefix-hardcoded.** The devcroft-owned-store trick that
  rescued mise does not work: a custom `HOMEBREW_PREFIX` means building
  nearly everything from source, turning `up` into an hours-long build.
- **`brew upgrade` mutates globally**, removing old Cellar versions and
  moving symlinks under running sandboxes.

**What Homebrew users actually want** is usually their host `git`, `ripgrep`,
or `fd` available inside the sandbox. That does not happen through
`devcroft.toml`, which cannot grant host directories (`[filesystem]` was
removed); add those packages to the project's declarative environment, or install
them in the sandbox's personal `brew` layer (below). Host tools stay a host matter; the project
environment comes from a qualified provider.

**Accepted, as something else: a personal layer (`add-brew-package-layer`,
1.0, a design until it lands).** The rejection above is of Homebrew as a
*provider*: something that reproduces a project environment. It stays.
What 1.0 adds is a per-sandbox, mutable layer on top of the project
environment. A session runs `brew install jq`, and zerobrew, linked into
devcroft's runtime, installs the bottle into that sandbox's own prefix
(`/opt/zb/<id>` on macOS, origin `brew:prefix`).

- **It doesn't meet the provider criteria and doesn't try to.** There's no
  lock, it isn't restored on recreate, and it's never part of the project's
  `closure` or `artifact` guarantee.
- **Each objection above is answered by scope, not by a fix:**
  - The prefix is per sandbox, not global.
  - It's relocated to a 12-character prefix, so bottles fit without a source
    build, and source builds are refused.
  - Nothing outside the sandbox changes.
- **Every surface labels it as personal:** `status`, `policy --render` and
  `why`.

### Rejected: apt, raw conda/mamba

**Properties that fail:** 2 and 3.

Globally mutable stores by design, no restorable lockfile. Note that
**pixi** (the conda ecosystem's declarative layer) does qualify for the
artifact tier — `pixi.lock` is complete with per-package sha256 and the
package cache is content-addressed. The rejection is of raw conda usage,
not of the conda ecosystem.

---

## 2. Dev Container features

### Rejected: letting the provider start and supervise the services

**Property that fails:** every provider's service runner needs authority
devcroft's runtime boundary exists to exclude — and each needs a
*different* one, which is why this is a rejection rather than an
integration task.

devcroft reads a provider's service *declarations* and runs them itself:
its own generated process-compose config, its own supervisor, its own
socket. The obvious objection is that this duplicates something the
provider already does. The obvious alternative — have the provider start
them, but **inside** the sandbox, after restriction, so the two-phase
rule is not violated — is not absurd, and two of the three reasons first
given against it were wrong. They are recorded here with the
measurements, because the question returns otherwise.

**What was wrong.** "The provider binary is not reachable inside the
sandbox" — false: the store is granted read and execute, so `devenv`
launched by absolute store path runs. And devbox and devenv are both
nixpkgs packages (0.17.5, 2.2.2), so a project can declare the provider
as one of its own, putting it in the closure by construction rather than
by luck of where it was installed. flox is not in nixpkgs.

"The provider's per-project state would collide between sandboxes" —
real but narrow. devenv tracks its supervisor with a PID file under
`.devenv/`, so a second start in the same directory is refused
(*"Processes already running with PID …"*, observed). But the primary
arrangement is one worktree per sandbox, which means one project root
each and no collision; the shared-root arrangement is the alternative
`add-port-allocation` offers, not the main path.

**What holds, measured against all three providers:**

| provider | what the service runner needs |
|---|---|
| devenv | the **nix daemon**, to create a GC root before starting anything — a store *write*. `--offline` does not avoid it, no flag skips it, and it is structural in devenv's source. |
| devbox | the daemon too (`nix path-info`), **and** it writes to `devbox.json`, adding `process-compose` as a package. |
| flox | cannot start services outside an activation at all: *"Cannot start services for an environment that is not activated."* |

Each is disqualifying on its own terms:

- Granting the **nix daemon socket** to a sandbox is not granting "a
  socket". It is the store's write side: a process that can talk to the
  daemon can realize derivations, which is provisioning authority inside
  the runtime boundary — the one thing the two-phase rule exists to
  prevent.
- A service start that **rewrites the project's manifest** contradicts
  "nothing resolves at `up`", which devcroft already enforces for devbox
  by byte-comparing the lockfile.
- flox's route would require running `flox activate` inside the sandbox,
  which "Environment resolves once, at `up`" forbids in as many words:
  per-session activation "would force the profile to grant flox
  internals forever".

**A corollary worth knowing before someone tries it on Linux.** There,
the sandbox can currently reach the nix daemon socket — Landlock does not
mediate AF_UNIX, which is the published gap `tests/unix_socket_not_mediated.rs`
asserts and `add-mount-isolation` closes at 0.2. So a provider-supervises
design would appear to work on Linux today and stop working when that gap
is closed. It would be built on a bug.

**What is given up by deciding this way**, stated so the trade is
legible: devcroft must translate each provider's declarations into its
own vocabulary, which is work per provider and loses whatever does not
map — the reason `fix-lossy-service-translation` exists, and the reason
every unmappable field is refused by name rather than dropped. What is
bought is one supervisor devcroft owns: uniform `status`/`ps`/`logs`
across providers, teardown verified by process absence, and one
service instance per sandbox rather than one per project.

### Decided: one supervisor, process-compose, behind a named seam

**Question this answers:** "why is process-compose hardcoded — what if a
provider's services are based on something else?"
(`fix-lossy-service-translation`).

**What is coupled, measured.** devcroft touches its supervisor at exactly
four points, and all four sit behind `services::Supervisor`: the
executable that must be in the resolved environment (`binary`), the config
devcroft writes for it (`render_config`), how it is launched
(`spawn_args`), and how it is asked what is running (`query`, HTTP over a
unix socket). Everything else in `src/services` is devcroft's own and
supervisor-agnostic: `socket_path`, `config_path`, `log_path`,
`artifact_dir`, `reconcile`, `ServiceState`. A supervisor answers in
devcroft's vocabulary; it cannot suppress `reconcile` by reporting
differently.

**What is not built: a second implementation, or any way to choose
one.** `services::supervisor()` is a function returning `ProcessCompose`,
not configuration. The reason is a measurement, not taste. The services
of every provider devcroft supports are process-compose-backed upstream:
flox uses it internally, devenv's `processes` are process-compose
processes, and devbox plugins ship `process-compose.yaml` files. A second
implementer today would be a test double. This project rejects that shape
elsewhere, for example when it dropped `up_with_resolution` as "a second
entry point whose only distinction is covering less of the real path". A
selection mechanism with one option is easier to add later than to remove
once something depends on it.

**The coupling that did lose information was the other one.** It was the
*declaration vocabulary*, `ServiceDecl`, not the supervisor. Provider
readers translating into it dropped keys they did not name: serde ignores
unknown fields, and flox's reader skipped its documented `systems`
outright. Since `fix-lossy-service-translation`, every reader (flox,
devenv, devbox) captures what it did not consume (`provider::Unconsumed`)
and refuses it by name at layer `provider`, before any state is written.
For devenv the refusal is limited to keys that *declare* something.
devenv's Nix submodule emits every option at its default, so an empty or
`false` value is not refused (`provider::first_declared_unconsumed` says
why the line is drawn there).

**What would change the answer:**

- a provider whose services are genuinely supervised by something other
  than process-compose, whose declarations do not map onto process-compose
  semantics;
- process-compose becoming unavailable, unlicensable, or incompatible.

In either case the trait above is the seam, and the second
implementation starts from those four methods rather than a blank page.

**If a second supervisor is ever built, it is devcroft's own code, not a
dependency.** No crate supplies one, measured: `duct` 1.1.2 and
`subprocess` 1.2.1 spawn processes, `command-group` 5.0.1 manages process
groups (useful for reaping), `procfile` 0.2.1 parses Procfiles, and
`supervisor` 0.1.0 is a placeholder. Nothing offers "supervise N processes
and expose their status". That is an application concern, which is why
process-compose is a binary everyone shells out to. A minimal supervisor
would be roughly 150 lines on `std`.

**And it would prove less than it appears to.** Such a supervisor would
test the *lifecycle* half of services only: does the keeper start it, does
`down` reap it, does `status` report it. It would test nothing about
service *semantics*. Restart policy, dependency ordering, readiness and
daemon handling are the reason process-compose was chosen
(`add-flox-services` decision 1). `reconcile` asserted against a
supervisor that always accepts is circular. Any change that builds one
must say this, because a green board looks the same either way.

### Rejected: `initializeCommand` (host-side lifecycle hook)

**Why:** it runs project-defined code on the host, outside any boundary,
before the environment exists.

This is the one devcontainer feature devcroft deliberately refuses to
match. A repository you just cloned should not be able to execute arbitrary
commands on your machine because you opened it. devcontainers accept this
because the host is where the container gets built; devcroft has no such
need — provisioning runs pinned tooling from a lockfile, never project
code.

The trust line in devcroft is not "before or after `up`". It is **pinned
tooling from a lockfile** versus **project code**. Provisioning is the
first. Hooks and sessions are the second, even though hooks are declared in
the same manifest.

If a project needs setup work, `hooks.post_create` runs it inside the
boundary under full policy. If that setup needs the network, the manifest
must say so in `network.allow`. A hook that fails because the policy is too
narrow is the system working, not a bug.

### Rejected: `postAttachCommand` (per-session hook)

**Why:** noise without a use case that shell rc files do not already cover.

Every new session running a command is surprising behavior in a tool whose
sessions are cheap and numerous — with a fleet of agents, a per-attach hook
multiplies invisibly. Shell startup files inside the environment do this
already, under the user's own control.

### Rejected: Docker-in-Docker

**Why:** it is a boundary hole, not a feature.

Exposing the host Docker socket inside a sandbox grants root-equivalent
control of the host — the sandbox is bypassed entirely, not weakened. This
is denied by baseline policy and is not configurable.

Note the irony worth stating in the FAQ: devcontainers need DinD *because*
the dev environment is itself a container. devcroft's environments are not
containers, so a project that needs to run containers can talk to the host
runtime the ordinary way, outside the sandbox, as an explicit choice by the
user rather than a hidden grant.

### Rejected: `privileged`, `runArgs`, `capAdd` equivalents

**Why:** escape hatches that let the manifest widen the boundary defeat the
model.

devcroft has exactly one place where capabilities are declared — the
manifest's `filesystem` and `network` sections — and one place where they
are enforced. There is no second channel that passes raw flags to the
backend. If a legitimate need cannot be expressed in the policy model, the
policy model should grow a reviewed, named capability; it should not grow
an arbitrary passthrough.

---

## 3. Covered differently (not gaps)

### Features registry → the provider's package set

devcontainer Features are a composable registry of installation scripts
distributed as OCI artifacts. devcroft does not reimplement this, because
nixpkgs is already a larger registry with stronger guarantees. Adding a
"feature" is `flox install <pkg>`.

The correct framing in documentation is not "devcroft has no Features" but
"Features are `flox install`".

### Prebuilds → binary caches

devcontainer prebuilds warm an image in CI. The equivalent is a Nix binary
cache or substituter, plus running `devcroft up` in CI to populate it.
This needs documentation, not code.

### `forwardPorts` → SSH

Editors connected over SSH detect and forward listening ports themselves.
devcroft supports `direct-tcpip` (`-L`) gated by policy. VS Code-specific
metadata like `portsAttributes` is the editor's concern, not devcroft's.

### `customizations.vscode.extensions` → editor settings

`remote.SSH.defaultExtensions` in VS Code settings installs a set of
extensions on every SSH host, including all devcroft sandboxes. This
belongs in the user's editor config, not in a per-project manifest.

### `remoteUser`, UID/GID mapping → devcroft's own, not a manifest's choice of ids

On Linux a sandbox's processes run as a user of their own, `devcroft` unless
`[identity] user` names another, with uid 1000, mapped onto the user who ran
`up` by a user namespace (`add-sandbox-identity`, mode `shared`). Files in the
workspace still belong to that user, so the bind-mount ownership problems
`remoteUser` exists for still do not arise. macOS maps no ids: there the
sandbox runs as the host user, and `up` says so.

A manifest cannot name a host uid, gid or account. A mode with a host uid of
its own (`separate`) is designed and not built; it would be the user's to
select, never a repository's. It was measured on Linux (2026-11-24): the
mapping works, and POSIX ACLs do not keep the user's access to files a sandbox
creates with an explicit mode such as `0644`.

### GPU access → not applicable

No virtualization layer sits between the session and the device. `/dev`
access is native, subject to filesystem policy.

### Secrets → `[env] forward`, or brokered at the proxy

The position originally recorded in `openspec/config.yaml` — "secret
injection delegated to the backend's credential proxy, never via mounted
files or plain env vars" — was written before either half had been
examined, and **neither half survived contact.**

- **"Never via plain env vars" was never achievable, and was not even the
  status quo.** Until `own-sandbox-environment`, every sandbox inherited
  the operator's entire shell: 101 variables measured, live tokens
  included. The position described an aspiration while the binary shipped
  the opposite by accident. What is true now is stricter *and* less
  absolute: a sandbox inherits nothing, and a value that has to come from
  the host arrives only because the manifest named it in `[env] forward`.
- **"Never via mounted files" cannot hold either**, for a reason
  `add-agent-workload` established separately: subscription/OAuth auth is
  file-based (`~/.claude/.credentials.json`) and has no env-var form.
  Refusing files would support API-key users only — exactly the users who
  need this least.

So there are two answers, and calling either one *the* answer is what
produced the bad rule:

- **`[env] forward` is the honest simple answer.** Names only, in a
  committed manifest, resolved from the invoking shell at `up`. It is
  auditable — the manifest says which host values a sandbox may see — and
  it makes no claim beyond that. `[env.vars]` is its committed-value
  sibling and must never hold a secret, which is why a name appearing in
  both is refused rather than resolved by precedence.
- **Brokering is the strong answer where the credential is one header**
  (`[[credentials.broker]]`, `add-agent-workload` 4b, built 2026-11-16).
  The real value goes to the egress proxy alone. The sandbox holds a
  placeholder, the proxy's session token, which the proxy swaps for the
  value on the way to `https://<host>`. `docs/agents.md` has the per-agent
  configuration. It is declared in the user's configuration rather than the
  manifest, since a key belongs to the user and not to the project.

**Revisited, not defended: what made the original rule unachievable.**
Brokering is what that rule wanted, and it still cannot be the only route,
because of two properties of the credentials themselves:

- **A subscription or OAuth login has no env-var form, and its refresh
  writes back to the file.** A proxy can hold a static value. It cannot hold
  a credential whose owner rewrites it in place on every refresh. So "never
  via mounted files" fails for exactly the users with a login rather than a
  key, and file delivery stays a separate, disclosed route
  (`add-agent-workload` task group 4).
- **Some clients exchange the key, or cannot reach a route.** Cursor trades
  its key for a session token that comes back into the sandbox, and it sends
  even a loopback endpoint as a `CONNECT`, which the proxy refuses (measured).
  For such a client the value has to be in the sandbox or not used.

So brokering narrows the rule's domain rather than restoring it: **a
header-borne key should be brokered, and anything else is delivered and
disclosed.** If a provider ever offers a static, file-free token for its
subscription login, the first property stops holding and this should be
revisited again.

Brokering moves the key out of custody, and that is all it moves. Code in
the sandbox can still *use* the key through the endpoint, for as long as
the sandbox is up (`docs/threat-model.md`, "Brokered credentials").

**The residual risk of a delivered credential is not solved by narrowness:**
any process in the sandbox can read a credential the sandbox was given,
including the project code an agent is editing. Narrowness and disclosure
are the mitigations. Isolation from the code under edit is not available
when the agent must run in the same boundary as that code.

---

## 4. Known gaps (containers are better here)

State these plainly in the README. Under-promising is cheaper than
retracting a claim after someone demonstrates a bypass.

### Security guarantee: one tier, and what it does not cover

devcroft has **one** isolation tier: nono with Landlock on Linux, Seatbelt on
macOS. It protects against accidents and careless commands, and it narrows
where data can go: with an allowlist, a request to a host not on it is
refused. It does **not** prevent exfiltration, since anything sent to an
allowed host still leaves (`docs/threat-model.md`). It is **not** a defense
against a determined attacker who controls the code running inside — the
entire host kernel syscall surface remains reachable, so a kernel bug is an
escape.

For a boundary stronger than that, run devcroft inside a VM. That is the
supported answer rather than a deflection: it is already how the macOS path
works. See `docs/threat-model.md` — use case B, unreviewed code in many
instances, is not served and must not be claimed.

Two rules follow, and they are not negotiable:

1. Claims are stated at the strength the one tier actually provides. devcroft
   never says "sandboxed" without saying what that protects against.
2. Backends document their own limits; devcroft inherits those limits rather
   than optimistic summaries of them.

### Removed: the gVisor hardened tier

**Property that fails: it cannot compose with the sandboxing core, and it
cannot support fleet.**

There was a second tier, backed by gVisor. It was built, and it worked —
`up`, `exec`, SSH and services all verified end to end against a real rootless
`runsc`. It was removed anyway (`remove-gvisor-backend`), and the code is
recoverable at the tag **`gvisor-backend-last`**.

Three reasons, in the order they carry weight:

1. **Landlock cannot confine anything that builds its own filesystem view.**
   `runsc` needs `mount()`; Landlock has no hook for `mount()` at any ABI
   version, so the two fail together with `EPERM` under any ruleset, however
   permissive — confirmed by elimination, including a ruleset granting `/` full
   read-write. Stacking the tiers was structurally impossible, not fiddly.
   Composing the other way would need gVisor to implement the Landlock
   syscalls, and would only restrict paths inside a root filesystem devcroft
   already constructs entirely.
2. **The middle was squeezed.** Below it, the process tier is cheaper and
   matches what devcroft is for. Above it, a VM is stronger and already
   required on macOS. A tier more complicated than the first and weaker than
   the second has to earn its place, and every new capability would have been
   designed twice.
3. **Rootless operation cost it the property it was chosen for**, though this
   reason is narrower than it first looks and the narrowing matters. `runsc`
   rejects its sandboxed-network mode under `--rootless`, so the tier could
   never have the per-instance netstack fleet wants. But port separation at
   that tier never came from `runsc` — it came from the network namespace
   devcroft requests in its own OCI spec, so a *deny-default* hardened sandbox
   did get its own loopback and did not collide. The host's port space was
   shared only once egress was granted. A tier whose port isolation vanishes
   the moment you allow network access still cannot carry fleet; but "it
   structurally lacks it" would be the overstatement `add-port-allocation`
   already caught once.

**Not a reason, recorded so the removal is not defended by more than the facts
support:** "a backend outside the sandbox library gets none of its
capabilities". Most of that library's modules — host filtering, supervisor IPC,
attestation, audit, snapshots — run in the supervisor, outside any sandbox, and
work regardless of backend. What genuinely could not transfer was the
capability-set-to-Landlock path and its ABI-level scoping. Real, but narrow.

**Kept:** the `SessionBackend` trait, so a future backend is an addition rather
than a re-architecture, and a written set of criteria any candidate must meet
(`remove-gvisor-backend`'s design.md). Also kept: three integration defects that
only appeared when real toolchains ran — mount destinations needing to exist in
the bundle beforehand, `root.path` needing to be absolute for gVisor's
symlink-escape guard, and `runsc exec` rejecting the `--` separator its
Docker-shaped equivalent accepts. None were in any documentation. Budget for
that class of defect in any sandbox integration.

**Revisit if** a candidate meets the recorded criteria — composes with or runs
beneath the sandboxing core, supports what fleet needs, runs real toolchains,
is called a security boundary by its own authors, and is reachable from Rust as
a library rather than only as a subprocess.

Under-promising is cheaper than retracting a claim after someone
demonstrates a bypass.

### Rejected (for now): non-rootless gVisor for netstack

> **Superseded by the removal above.** The tier this entry is about no longer
> exists, so its conclusion is no longer load-bearing. Kept because the
> measurements are: they are why `remove-gvisor-backend`'s third reason is
> narrower than it looks, and the cost table at the end is the record of what
> non-rootless operation would actually have required. Read it as evidence,
> not as a live decision.

gVisor's per-sandbox netstack (`--network=sandbox`) would let a loopback
bind inside one sandbox stay invisible to every other sandbox and the
host — closing the listen-socket/port-conflict gap the process tier
already has (see `docs/ssh-validation.md`) at the `hardened` tier too.
It requires giving up rootless mode: `runsc` rejects `--network=sandbox`
combined with `--rootless` outright, and devcroft runs unprivileged
everywhere by design (Landlock itself needs no privilege; nono drops
root before exec). The property that fails: an unprivileged host process
cannot get gVisor's own network isolation, full stop — this is not a
devcroft configuration gap to work around, it is `runsc`'s own
documented behavior, confirmed by an earlier draft of `add-gvisor-backend`
having assumed otherwise and having to be corrected before any code
shipped against it.

`add-gvisor-backend`'s hardened tier therefore shares the host's network
namespace (`--network=host` when the manifest grants egress, `--network=
none` otherwise) — the tier's real, delivered guarantee is Sentry's own
user-space syscall boundary, not a network story stronger than the
process tier's. `[network]`'s domain-level allowlist is not enforced at
this tier at all (nothing threads it into anything gVisor-facing); a
manifest that grants egress gets unfiltered host network access under
`hardened`, a real known gap, not a silently-dropped enforcement.

**Corrected, verified live (add-flox-services task 6.5):** an earlier
version of this entry also claimed "Landlock defense-in-depth on Sentry
itself" as part of the delivered guarantee. That layer existed in code
(`src/gvisor/runner.rs` wrapped `runsc run` in a Landlock ruleset) but
was never exercised against a real unprivileged user namespace until
this devcontainer could finally run one — and it turned out to make
`--rootless` bootstrap fail unconditionally: `runsc run`'s own chroot
setup issues a `mount()` call to change mount propagation, which returns
`EPERM` under *any* active Landlock ruleset regardless of what it grants
(confirmed by elimination, including a maximally permissive one).
Landlock cannot mediate `mount()` in any current ABI, so this was not a
grant to widen. Removed rather than narrowed — see
`src/gvisor/runner.rs`'s module doc for the full evidence trail. The
tier's actual boundary was always Sentry's own seccomp/ptrace
confinement; the Landlock layer never added anything that worked.

**Not reopened by `use-nono-library`.** That rewrite landed after this
removal, so the question is fair on timing — but it does not bear on this,
for two independent reasons. It moved the *process* tier from exec'ing
`nono wrap` to calling `nono::Sandbox::apply_auto` in-process, whereas the
removed layer never went through nono in either form: it used the
`landlock` crate directly, which is why removing it dropped that
dependency from `Cargo.toml` outright (it survives in `Cargo.lock` only
transitively, through nono). And the constraint is the kernel's, not an
integration detail — whatever code path installs the ruleset, the result
is a process with an active Landlock ruleset, which is precisely what
`runsc`'s `mount()` gets `EPERM` from. No library API can grant what the
LSM does not mediate.

**Measured, 2026-08-23** (`runsc release-20260810.0`, arm64, this
devcontainer). The "Revisit if" below hypothesized that the privilege
needed might be narrow. It was measured rather than argued, and the
hypothesis did not survive — the requirement is *wider* than the entry's
framing assumed, not narrower. As uid 1000, by elimination:

| configuration | result |
|---|---|
| `--rootless --network=none` | works |
| `--rootless --network=host` | works |
| `--rootless --network=sandbox` | rejected: "sandbox network isn't supported with --rootless" |
| `--network=sandbox` | `cgroup.subtree_control: read-only file system` |
| `--network=sandbox --ignore-cgroups` | `newuidmap failed` |
| `--network=host --ignore-cgroups` | "unable to run a rootless container without userns" |

Two things follow. First, `newuidmap` is a requirement of *any*
non-rootless run by an unprivileged user, not of netstack — netstack is
only the reason to want non-rootless. Second, running `runsc` as root
clears the userns/`newuidmap` requirement entirely and then fails at
`can't run sandbox process in minimal chroot since we don't have
CAP_SYS_ADMIN`. So the grant is not a narrow setuid helper: it is root
*plus* `CAP_SYS_ADMIN` in the container's bounding set — materially
closer to the blanket privileged container this entry rejects than to the
nix-daemon precedent it invokes.

One caveat on the evidence: this devcontainer also cannot run the
unprivileged non-rootless path at all, because `newuidmap` fails here even
for a single-line self-map. Ruled out by measurement, not assumed —
`nosuid` (overlay is `rw,relatime`), any LSM (none active), `no_new_privs`
(0), seccomp (0, `unconfined`), nested userns (init userns, identity map),
missing subuid ranges (`vscode:100000:65536` present), and setuid being
broken (`passwd -S` reads `/etc/shadow`, so elevation works). That failure
is environmental. It does not affect the root-path finding above, which is
what determines the cost.

**Revisit if:** a future backend change is willing to trade rootless for
netstack behind an explicit privilege grant. The shape originally imagined
here — the NOPASSWD sudo rule this repo already gives flox's nix-daemon
for the one root action it actually needs — is now known *not* to be
sufficient; the measurement above is the cost to argue against. Recorded
as a real option in
`add-gvisor-backend`'s own Open Questions, not chosen there either.

### Conditionally accepted (opt-in macOS ARM64 backend): a libkrun-backed VM tier

**Property that fails: the boundary it adds does not cover the thing devcroft
is for.** A microVM hardens the host *kernel* surface. It does not harden the
shared filesystem, and the shared filesystem is devcroft's entire proposition.

This entry exists because the question is a fair one and the obvious rebuttal
is wrong. "We already removed a second tier" does not answer it: two of the
three reasons `remove-gvisor-backend` gave **do not apply here**, and pretending
otherwise would be defending a decision instead of revisiting it, which this
file forbids.

**The prompt.** [ArcBox](https://github.com/arcboxlabs/arcbox) (Rust,
Apache-2.0) ships `abctl claude`: Claude Code in a disposable Firecracker
microVM, permission prompts off *"because the microVM — not the prompt — is the
isolation boundary."* That is devcroft's flagship use case with a stronger
boundary underneath it, working today.

**Firecracker itself is not available to devcroft, for a structural reason.**
It is a binary with a REST API over a unix socket — the `firecracker` crate on
crates.io is a *client SDK for that API*, not the VMM. ArcBox spawns
`/usr/bin/firecracker` and `jailer`. devcroft's standing requirement is that
the keeper "SHALL NOT be executed as a child of a separate sandboxing binary",
so this is out before any trade is weighed.

**[libkrun](https://github.com/containers/libkrun) is the version that fits
the architecture.** Apache-2.0, Rust, a *dynamic library*: the calling process
becomes the VMM. KVM on Linux, Hypervisor.framework on macOS/ARM64 — natively
on both platforms, macOS 14+, **no nested virtualisation**, unlike ArcBox's
M3-or-newer requirement, which exists only because Firecracker must run inside
a Linux guest. `libkrun-sys` publishes FFI bindings. Structurally it is the
same shape as `nono::Sandbox::apply_auto`: link it, and restrict yourself.

#### Against `remove-gvisor-backend`'s three reasons

1. **"Cannot compose with the sandboxing core" — does not apply.** That reason
   was specific: `runsc` issues `mount()`, and Landlock cannot mediate
   `mount()` at any ABI, so `EPERM` under any ruleset. libkrun needs no host
   `mount()` — virtio-fs is served by the VMM in userspace, and the guest's own
   mounts happen inside the guest kernel where host Landlock never sees them.
   The composition is also the *better* direction: the VMM is devcroft's own
   process, so it self-restricts first and the VM inherits whatever the process
   tier granted. The one ordering constraint is the trick devcroft already
   uses — `/dev/kvm` must be opened before restriction, exactly as the listener
   sockets are.
2. **"Cannot support fleet" — does not apply.** Rootless `runsc` shares the
   host network namespace and rejects sandboxed-network mode, so instances
   collided on ports. Each libkrun microVM has its own guest kernel and its own
   network stack by construction.
3. **"Occupies a squeezed middle" — transforms rather than disappears, and this
   is the reason that survives.** The gVisor tier was more complicated than the
   process tier and weaker than a VM. libkrun is not in that middle: it *is*
   the "above" option. So the argument changes shape — from "why this tier"
   to "what does devcroft-embeds-a-VM buy over devcroft-inside-a-VM, which is
   already the supported answer and already how macOS works?" The honest answer
   is per-sandbox granularity: N agents, N kernels, one host, instead of one VM
   around everything. That is exactly fleet's claim, and exactly where the
   objection below lands.

#### What actually fails

**libkrun's own README, on virtio-fs:** *"libkrun does not provide any
protection against the guest attempting to access other directories in the same
filesystem, or even other filesystems in the host. A mount point isolation
mechanism from the host should be used in combination with virtio-fs."*

**Corrected on re-reading, the day after this entry was first written.** The
first version said macOS fails here for lack of a mount-namespace equivalent.
That conflated *no mount namespace* with *no filesystem confinement*, and they
are not the same thing. What libkrun asks for is "a mount point isolation
mechanism"; what it needs is a bound on **what the VMM process can reach**,
because virtio-fs is served by the VMM in userspace and every guest file
request becomes an ordinary host syscall from that process. Seatbelt and
Landlock both do exactly that, and devcroft self-restricts before doing
anything else. The mechanism exists, on both platforms.

The macOS filesystem gap that *is* published points the other way, too: a grant
does not cover the symlinked spelling of its own path — **over**-restriction. It
cannot widen anything.

What survives is narrower, and is a design constraint rather than a blocker:

- **The VMM's own grants become guest-reachable.** Whatever the VMM needs for
  itself — kernel image, disk images, snapshots — is inside its own policy, so
  the guest can traverse to it through virtio-fs. The mitigation is the one
  devcroft already uses for listener sockets: open them before restriction and
  hold fds, so they need no standing path grant.
- **Policy, not structure.** A mount namespace makes other paths *not exist*;
  Landlock and Seatbelt make them *denied*. For virtio-fs, denied is sufficient
  — the VMM's syscall fails and the guest gets an error. This is a robustness
  preference, not a hole.

So the filesystem objection does not carry the weight first placed on it. What
still decides this entry is reason 3 above, plus the costs below.

Note the contrast with gVisor, which had the opposite shape: `runsc` built the
entire root filesystem, which is why Landlock *inside* it was judged near-zero
marginal value. libkrun shares a host directory, so the host-side mechanism is
load-bearing rather than near-zero — which is an argument *for* devcroft's
existing tier being kept underneath a VM, not against the VM.

**And on TSI:** *"the VMM and the guest should be considered to be running in
the network context. As such, you should apply on the VMM whatever restrictions
you want to apply on the guest."* The egress proxy and the `NetPort` gate stay,
unchanged and still necessary. A VM tier adds a kernel boundary and removes no
existing mechanism.

**Cost, named rather than gestured at.** `libkrunfw` — the guest payload, i.e.
the kernel — is GPL-2.0-only and LGPL-2.1-only. devcroft is Apache-2.0.
Dynamic linking against LGPL is ordinarily fine, but "ordinarily" is not an
answer this project accepts on a licensing question, and
`THIRD-PARTY-LICENSES.md` exists because §4(a) obligations are taken
literally here. Beyond that: two shared libraries at runtime rather than a
cargo-only dependency, so `cargo install devcroft` stops being sufficient; and
a guest root filesystem to provision, which the closure-tier providers would
have to materialise inside the guest or reach through virtio-fs — reopening
the objection above.

#### Why not pair Firecracker with something on macOS

The obvious alternative is to keep Firecracker on Linux and use a macOS-native
VMM beside it. Both candidates cost more than not using Firecracker at all:

| | platform | shape | fit |
|---|---|---|---|
| Firecracker | Linux/KVM only; on macOS only *nested* in a Linux VZ guest | binary + REST over UDS | fails the no-external-binary requirement; nesting costs M3-or-newer and macOS 15+ |
| Apple `container` / Containerization | **macOS 26 only** | Swift framework + CLI, Apache-2.0, VM-per-container over Virtualization.framework | external binary or Swift FFI, and macOS-only, so a Linux answer is still needed |
| Virtualization.framework directly | macOS only | ObjC/Swift framework | second VMM to write and maintain; heavier per VM than a microVM |
| libkrun | Linux (KVM) **and** macOS/ARM64 (HVF), macOS 14+ | dynamic library | one API, both platforms, no nesting |

The pairing options all produce **two backends, two guest models and two
provisioning paths**, on top of a macOS floor of 26 (Apple) or M3-plus-15
(nesting). libkrun's appeal is precisely that it removes the need for a
combination: the reason to prefer it is not that it is a better VMM, it is that
there is only one of it.

**Revisit if:** the use case changes from "code the user controls, in many instances" to
"unreviewed code", which is `docs/threat-model.md`'s use case B and is
currently, deliberately, not served. Under that change the trade inverts: a boundary
that covers the kernel but not the shared directory is still worth more than
one that covers neither, and the answer would be to stop sharing the
directory — which is ArcBox's answer, and a different product.

#### Owner decision on criterion four: the boundary is integrator-owned (2026-11-20)

`evaluate-microvm-runtimes` measured libkrun against the five criteria from the
gVisor removal entry above. Four are met or partly met. The fourth fails
as written: "is called a security boundary by its own authors". libkrun's
pinned `security-model.md` describes the VM boundary but hands host-device and
resource confinement to the integrator. The design requires an unmet criterion
to stay visible with the owner's decision on it. This is that decision.

**Decided: for libkrun, criterion four is accepted as an integrator-owned
boundary rather than an author-claimed one.** The reason is that devcroft's own
mechanism confines libkrun on both sides:

- **On the host, outside the VM:** the helper that becomes the VMM applies the
  host sandbox to itself before the first vCPU runs. This is measured on macOS
  ARM64, where the sandbox is Seatbelt.
- **Inside the guest:** the keeper applies nono (Landlock) to itself before
  serving, with negative controls checked after restriction. This is measured
  on both macOS adapters.

**What this changes and what it does not:**

- **The criterion is not reworded for every candidate.** A future VMM still
  needs an author-claimed boundary, or a decision of its own. hvi does not need
  one, because its authors claim a hostile-guest boundary at the pinned
  revision, although no external audit exists.
- **No security claim is added.** After a VMM escape, code lands in a process
  confined by the host sandbox, which is the same boundary the process tier
  already has. The guarantee devcroft states for that boundary still holds:
  accident protection, not a security boundary (`docs/threat-model.md`). A
  microVM adds a layer in front of it. It does not raise what devcroft
  promises.
- **The production no-go stands.** The evaluation's other required evidence
  has not been produced:
  - confinement of hostile preparation code, and production admission,
    resource and credential lifecycle;
  - physical suspend/resume and the other untested fault points;
  - stop semantics ported into the production controller;
  - native Linux runners with per-platform release criteria.

  Task 4.5 stays open, because it also needs acceptance of the thresholds and
  release criteria. This entry stays "Rejected (for now)".
- **The decision covers macOS ARM64 only.** On Linux the host-side layer would
  be Landlock, which does not mediate AF_UNIX
  (`tests/unix_socket_not_mediated.rs`). Landlock-before-vCPU ordering for
  libkrun under KVM has not been measured, so the decision does not carry over
  until that row exists.

**Revisit if** the host-side layer cannot be applied before the vCPU on a
platform, if libkrun's security model changes, or if `docs/threat-model.md`'s
use case B (unreviewed code) becomes a goal. Under use case B, an
integrator-owned boundary resting on an accident-protection sandbox is not
enough.

#### Owner decision on task 4.5: conditional opt-in adoption on macOS ARM64 (2026-11-26)

On the consolidated evidence in
`experiments/microvm/results/macos-arm64-evaluation-assessment-v15.json`, the
owner closed `evaluate-microvm-runtimes` task 4.5 with four explicit decisions:

- **VMM selection & scope:** Conditionally accept **libkrun 2.0** as the
  opt-in/experimental microVM backend on **macOS ARM64** (unlocking
  `add-vm-project-runtime` implementation). The process tier remains the
  default. `hvi` is not selected and remains a working reference alternative
  whose pinned API lacks balloon/page-reporting and Linux ordering parity.
- **Thresholds accepted:** Accept the original E5 numeric no-go thresholds in
  `experiments/microvm/fixtures/no-go-thresholds.json` (`4096 MiB` post-build/60 s
  idle per environment, `600 s` cold preparation with downloaded inputs, `5 s`
  agent-session start in a prepared VM, `8 GiB` physical storage per
  environment) for the next phase, backed by the 180-case hardened density
  rerun (`383.36 MiB` idle max, `2.05 GiB` runtime storage / `6.59 GiB`
  single-environment private builder, `1.20 s` Codex / `1.52 s` Claude start,
  `3.98–5.60 MiB`/VM 8-VM controlled recovery residual).
- **Platform & release criteria:** Ship **macOS ARM64** (macOS 14+, Apple
  Silicon) opt-in first. `linux-arm64-native`, `linux-x86_64-native` and
  `macos-x86_64-native` remain explicitly unsupported (`not-run`) until
  dedicated native runners exist and pass E3 (Landlock + seccomp pre-vCPU on
  Linux) with mandatory tests that fail rather than skip; nested VZ/KVM
  diagnostics do not qualify native Linux.
- **Security guarantee & revised architectural premises:** Keep
  `docs/threat-model.md`'s **accident protection** guarantee (use case A); do
  not claim use case B (unreviewed/hostile code). Note that the evaluated
  architecture replaced two original premises recorded above: it uses private
  ext4 disks plus SSH/SFTP rather than `virtio-fs`, and boots an external Linux
  6.12.95 kernel rather than `libkrunfw`. Accept the remaining costs for the
  opt-in track: maintaining the four local `libkrun` patches (host half-close,
  macOS ARM64 PSCI reset/poweroff exit, vsock host backpressure, vsock
  hardening), Linux kernel GPL distribution/provenance obligations, and
  non-`cargo install` distribution / ad-hoc `com.apple.security.hypervisor`
  signing.
- **General production / default adoption remains blocked** until the open
  gates close: host-enforced confinement of hostile preparation code,
  production controller/supervisor stop-receipt integration, physical host
  suspend/resume and remaining fault coverage, credential brokering, and
  dedicated native Linux runners before any Linux claim.

**Revisit if** any of the four local `libkrun` patches cannot be maintained across
upgrades, pre-vCPU host confinement fails on a target platform, a measured
sample breaches the accepted E5 thresholds, or use case B becomes a product goal.

#### Owner decisions for `align-vm-runtime-with-native` (2026-11-28)

The `microvm` branch does not merge into `dev` until VM mode offers what the
native process tier offers for the same `devcroft.toml`: the provider's
environment, shell and base userland, with the same provenance record.

- **Egress needs a grant from the first run.** A host in a project's
  `network.allow` reaches a VM only when a user-owned grant bound to that
  project and definition covers it. `up --vm` refuses an ungranted host and
  names the command that grants it. There is no warning-only period, so what
  `policy --render` shows is what the host proxy enforces.
- **`runtime grant` is not manifest approval** (2026-12-31). A grant accepts the
  hosts and names a project asks for. The user's own credentials follow
  `devcroft trust`, as they do natively, and an untrusted checkout runs in a VM
  without them. See `align-vm-runtime-with-native` design D9.
- **nix is the first provider requalified for the Linux guest.** The experiment
  already materialized and verified an ARM64 Nix closure offline. flox, devbox,
  devenv, mise and pixi follow; swift stays native-only.
- **The workspace is shared through `virtio-fs`, and so are HOME and TEMP.** The
  guest sees the project directory live, read-write, at the path it has on the
  host. The sandbox's HOME (`<project>/.devcroft/<name>/home`) and its own
  scratch directory (the 0700 directory under `/private/tmp/dc-<uid>`, named by
  `TMPDIR`, `TMP` and `TEMP`) are shared the same way, so a session finds its
  files where a native session would. `runtime sync-in`, `sync-out` and
  `up --sync` go away.

  This **reverses** the 2026-11-26 premise "private ext4 disks plus SSH/SFTP
  rather than `virtio-fs`" for these three directories; the guest's own system
  state stays on its private disk. The trade accepted: guest root can write
  anything in those three directories, which is the exposure a native sandbox
  already has to the project root, its home and its scratch, and no more. The
  helper's Seatbelt profile grants those three directories and nothing else of
  the host filesystem. `virtio-fs` is served by the VMM in userspace, so it is
  new attack surface and needs its own qualification (performance on small
  files, macOS–Linux semantics, crash behavior) before the merge gate passes.

### No resource limits (yet)

Landlock and Seatbelt constrain access, not consumption. A session can
exhaust host CPU or memory. With a fleet of agents this matters — one
runaway build can take down the host. Containers get cgroups for free.

Planned mitigation: cgroup v2 scope units per keeper on Linux. macOS has no
comparable mechanism, so the gap there is likely permanent.

**Revisit target moved.** This used to say "revisit at the hardened tier",
because `runsc` integrates with cgroups directly and the process tier has no
equivalent. That tier is gone (see the removal entry above), so the door it
opened is closed with it. Resource limits are now `add-linux-agent-fleet`'s,
where they are foundational rather than incidental: one delegated cgroup v2
scope per agent, which yields limits, atomic teardown via `cgroup.kill`, and
the metrics `ps`/`status` would report — three things from one mechanism.

### No inter-sandbox process isolation (MVP)

Landlock does not hide processes: no PID or mount namespace separates
sandboxes, so this remains structurally true. Planned mitigation: PID and
mount namespaces layered over Landlock on Linux (still container-free, no
images involved). macOS has no namespace equivalent, so fleet-grade
separation there is Linux-only.

**Corrected, verified live (`tests/process_tier_landlock_boundaries.rs`):**
"can see and signal each other's process trees" turned out to overclaim
what actually reaches through the shared namespace. On a Landlock **ABI
V6** host, a sandboxed process can do neither: V6's signal-scoping LSM
hook blocks `kill()` against a process outside the sandbox (`Operation not
permitted`), and the pre-existing default-deny filesystem policy already
covers `/proc/<pid>/*` like any other ungranted path (`Permission
denied`) — closing both without any namespace doing the enforcing. This
is kernel-version-dependent: ABI V6's signal scoping is new enough that
older kernels this project still supports would plausibly reproduce the
original claim. `doctor`'s `kernel: Landlock V6` line is how to tell
which regime a given host is in — this decision entry was wrong to state
the gap unconditionally rather than naming that dependency. **The signal
half of this is now the `signal-isolation` entry in
`src/backend_capabilities.rs` (`enforced-with-named-degradation`, naming
the same ABI dependency this paragraph found); the process-visibility
half — no PID/mount namespace, so one sandbox can still enumerate
another's process *list*, signal scoping notwithstanding — is
`inter-sandbox-process-visibility` (`not-adopted`, unchanged by
`add-mount-isolation`'s own deliberate choice not to take a PID
namespace). Both surfaced by `devcroft doctor`; treat this paragraph as
the history, the matrix as the current answer.**

### Cooperative network filtering

Domain-level allowlists on process-level backends require a proxy the
sandboxed process cooperates with. A process that deliberately bypasses the
proxy — raw sockets, direct IPs — is not stopped by this mechanism on all
platforms. Where an aspect cannot be enforced on the current host, `up`
says so once, and `doctor` lists it. Nothing is silently dropped.

**Corrected, verified live (`tests/process_tier_landlock_boundaries.rs`):**
"raw sockets, direct IPs — not stopped" doesn't hold on Linux as stated.
Tested directly: with `network.default = "deny"` (allowlist or not),
`policy --render` still shows `network.block: true`, and a raw socket
connecting to an IP with no relation to any allowed domain gets a
kernel-level `Permission denied` — nono's own Landlock network scoping,
not a proxy hint a raw socket simply never talks to. macOS Seatbelt is a
different backend and this correction doesn't extend to it — the original
claim stands there. Left genuinely open, not claimed as safe: whether the
*allowed* domain's own resolved-IP scope is wider than intended (a
different service on the same allowed IP, or DNS-rebinding-shaped
tricks) — untested, and a real candidate for the next thing to check
before trusting this further.

**Superseded on Linux by `add-egress-proxy`, which closes what this entry
called genuinely open at the top level.** The section title itself is now
only half true: filtering by *hostname* still requires the proxy's
cooperation (the kernel gate has no concept of a domain name), but "a
process that deliberately bypasses the proxy is not stopped" no longer
holds for anything, allowed domain or not — `NetworkMode::ProxyOnly`
denies every direct `connect()` except to the proxy's own port, so there
is no raw-socket path around it to any destination, allowlisted or not.
The resolved-IP-scope gap this entry left open is unchanged and is
`nono::HostFilter`'s own stated limit (link-local addresses are denied
regardless; a same-IP different-service risk on an *allowed* domain is
not). **Current per-platform status lives in `src/backend_capabilities.rs`
(the `domain-filtering` entry, surfaced by `devcroft doctor`), not
here** — this section is the history of how that status was corrected
twice; the matrix is the one place a reader should trust for what is
true *right now*.

### Service sidecars: delivered, with one gap named below

devcontainers compose with Docker Compose for databases and other
services. devcroft now has the provider-native equivalent
(`add-flox-services`): a flox environment's documented `[services]`
declarations are read host-side at `up`, started **inside** the sandbox
after restriction, supervised for the sandbox's lifetime, and reaped at
`down`. `status`/`ps`/`logs` report them; no new command was added.

**devcroft supervises, the provider declares — and that split has a
cost worth stating.** devcroft does not shell out to `flox services`:
doing so would need the flox binary and its internals executable inside
the compiled profile, which is exactly what the "environment resolves
once" invariant rejects for per-session activation, and for the same
reason. Nor does it consume flox's own generated `service-config.yaml`,
an undocumented artifact whose process-compose binary belongs to flox's
closure rather than the environment's. Instead devcroft generates a
process-compose config it owns, from the published schema.

The consequence: **`flox services status` run by hand shows nothing**,
because flox did not start these processes. `devcroft status`/`ps`/`logs`
are where they appear, and `devcroft doctor` says so explicitly in any
project that declares services, rather than leaving the empty list to be
misread as "my services never started". The other half of the cost is
that `process-compose` must be declared in the project's own
environment — a devcroft implementation choice leaking into the
project's manifest, accepted as the lesser evil against depending on a
binary the environment never declared.

### Two sandboxes declaring the same service port still collide

**Property that fails:** nothing separates the two sandboxes' loopback.

A committed `devcroft.toml` describes an *instance*, so every git
worktree of a repo declares the same port, and two sandboxes both asking
for 5432 collide with `EADDRINUSE`. At the `process` tier there is no
PID/mount/net namespace separation between sandboxes (`add-mvp-core`
design.md Decision 5), so both are binding the same host loopback.

**No longer unconditional, and this entry said it was.** When it was
written there was one tier and no namespace, so the collision was real at
any N > 1. `add-mount-isolation` and the network-isolation work changed
that on Linux: a sandbox declaring services or `network.ports` gets its own
network namespace and its own port table, so N worktrees binding the same
port no longer collide there.

**On macOS it remains exactly as described above**, because namespaces are
Linux-only and nothing replaces them. Measured on macOS 15: two worktrees
of one repository, each brought up as its own sandbox, both declaring the
same port — the second `bind()` fails with `EADDRINUSE`, the same failure a
third process on the host would get, and the host's `lsof` sees the
sandbox's listener. `docs/known-gaps.md` carries the measurement.

So the honest one-line answer is platform-dependent, and stating it
without the platform — in either direction — is how this entry and the
`known-gaps` entry came to contradict each other.

**What a macOS user does instead is not "wait for a namespace".** The
common case is two worktrees on two branches running dev servers, and it
works today with one committed manifest: declare `forward = ["PORT"]` and
let each worktree's shell supply the value. Measured, both listening at
once. The mechanism is that `[env] forward` reads the invoking shell, and
two worktrees differ there even though they share the manifest — the same
asymmetry `--name` exploits for sandbox identity. `docs/known-gaps.md`
carries the recipe and its three limits, the main one being that the
service must read the variable.

Options that were weighed and are *not* the answer, so they are not
proposed again:

- **A separate subnet or address per sandbox** — loopback aliases
  (`sudo ifconfig lo0 alias 127.0.0.2 up`), or a virtual interface with
  its own subnet. This is the idea that suggests itself first, and the
  reason it does not work is worth stating precisely, because "give each
  sandbox its own network" sounds like the right shape.

  **The machine already has more than one subnet, and it already works —
  for the case that was never the problem.** Measured on a Mac with
  `127.0.0.1` and `192.168.1.159`:

  | bind A | bind B, same port | result |
  |---|---|---|
  | `127.0.0.1` | `192.168.1.159` | **both succeed** |
  | `0.0.0.0` | `192.168.1.159` | `EADDRINUSE` |
  | `0.0.0.0` | `0.0.0.0` | `EADDRINUSE` |

  So separate addresses do separate ports — and adding more of them
  changes nothing, because `0.0.0.0` means *every address on every
  subnet, including ones created later*. A wildcard bind reserves the
  port across the whole stack, and the wildcard is the common default.

  The distinction that matters: **a subnet gives you more addresses in one
  shared binding table; the collision is a property of the table, not of
  the address space.** What separates two sandboxes is a second binding
  table — a network namespace on Linux, or a VM. Creating subnets is
  strictly worse than the `forward = ["PORT"]` recipe above: it needs
  root, and it still depends on the service binding a specific address,
  which is the same cooperation the recipe needs without the root.
- **`SO_REUSEPORT`** — a trap rather than a solution. Measured: both
  sockets bind successfully and the kernel then **load-balances
  connections between them**, so each worktree would serve a random half
  of the other's traffic. It fails by working.
- **A microVM per sandbox** — the only mechanism that gives real
  separation on macOS, and rejected above on a different axis. If port
  separation ever becomes the deciding requirement, that entry is where
  the argument reopens, not this one.

  **Do not reject it for the wrong reason.** The obvious objection is
  that Apple's hypervisor APIs need a signing entitlement and devcroft
  ships an unsigned binary. Measured on macOS 15 / arm64, and it is not
  true as stated:

  ```
  hv_vm_create() unsigned                       -> 0xfae94007 FAIL
  hv_vm_create() + com.apple.security.hypervisor
                 signed ad-hoc (codesign -s -)  -> 0x0 SUCCESS
  ```

  `com.apple.security.hypervisor` is honoured under an **ad-hoc**
  signature, with no Apple developer account. What it does require is a
  post-build `codesign` step, which `cargo install` does not run — so the
  real constraint is *distribution*, not capability, and it is answerable
  by a Homebrew formula or an npm postinstall. (Only the Hypervisor
  entitlement was measured; `com.apple.security.virtualization`, which
  the higher-level Virtualization.framework needs, was not.)

  Three reasons that do hold, and they are about fit rather than
  permission:

  - **`Hypervisor.framework` "directly" means writing a VMM.**
    `hv_vm_create` gives a CPU and memory: no devices, no virtio, no
    block device, no network, no filesystem sharing, no bootloader.
    libkrun *is* that layer, which is why it is what this document
    evaluated rather than the raw framework.
  - **The guest would be Linux, and that removes the toolchain on the
    platform that needs it most.** Xcode, `swift`, `codesign` and the
    macOS SDK do not run in a Linux VM, so the `swift` provider — the one
    provider that exists *because* it is macOS-native — could not run
    inside one. Port separation would be bought by giving up the thing
    being sandboxed.
  - **The shared filesystem becomes virtiofs.** devcroft's proposition is
    the project's real directory on the real filesystem; a VM makes it a
    share, with different semantics and a performance cost. That is the
    same objection the libkrun entry above already records.

The tier-dependence this entry used to describe is worth keeping as history,
because getting it wrong cost a correction once. The hardened tier's port
separation never came from gVisor's netstack — it came from the network
namespace devcroft requested in its own OCI spec, so a deny-default hardened
sandbox did *not* collide, while one with egress granted did. That nuance died
with the tier; what survives is the lesson that the separation was devcroft's
doing rather than the backend's.

So the separation that does exist comes from the namespace devcroft asks
for in the OCI spec, not from gVisor's own netstack — which is
unavailable under `--rootless` for the reasons the netstack entry above
records.

**Addressed where the collision remains, by `add-port-allocation`.** A
`network.services.<name>.var` request gets a free loopback port chosen per
sandbox wherever the loopback is shared (`network.default = "allow"`, or
macOS), recorded and reused, substituted into that service's config and
reported by `status`. What is still true: a service whose command hardcodes
its port cannot be moved (and is refused at `up`, naming it), a port chosen
while a sandbox is down can still be lost to another listener (announced
when it is), and N worktrees still need distinct sandbox names, which is
`add-agent-workload`'s.

### Moving a service's port by rewriting its command

**Property that fails:** devcroft does not own the command, and cannot parse
it reliably.

A provider-declared service's command is arbitrary shell the project wrote
(`postgres -p 5432`, `serve --port=${PORT:-3000}`). Finding the number in it
means parsing that shell, and changing it means devcroft rewriting project
code it does not own: a service that then failed would fail in a command
the user never wrote. `add-port-allocation` substitutes a *variable* the
service already reads instead, and refuses, naming the service, when the
service's command never reads it. It looks for the reference and never
parses a port out of the command.

### Offsetting every declared port by a per-sandbox constant

**Property that fails:** the user cannot predict the result.

Adding, say, 100 per sandbox to every declared port avoids collisions
without any cooperation, and silently changes the meaning of a number the
user did write. Every debugging session starts by discovering that 5432 is
not 5432, and nothing in the manifest says what it is instead. Allocation
leaves a declared port alone, moves only a port the manifest asked to have
chosen, and reports the choice.

### Keeper is a single point of failure per sandbox

The keeper is the one resident process a sandbox's control socket, SSH
socket, and every live session route through (Decision 1). If it dies — an
unhandled panic, `SIGKILL`, an OOM kill — every session inside that sandbox
dies with it; there is no live failover to a standby process the way an
orchestrator might reroute traffic to a replacement container. `up`'s
health check (`lifecycle::state::health`) detects a dead keeper on the next
command and recovers by starting a fresh one (`UpOutcome::Recovered`), but
any process state the old keeper held — running builds, shells, servers —
is gone, not migrated. This is the same trade a devcontainer restart makes,
disclosed rather than silent: acceptable for a dev sandbox, not a model
for a fleet that needs live failover across many keepers without losing
in-flight work.

**The blast radius now includes services** (`add-flox-services`). The
keeper owns the service supervisor's lifetime — it has to, since `up` is
a short-lived CLI process and a disconnected session is escalated after
two seconds — so a dead keeper takes every service in that sandbox with
it, database included. This widens an already-published gap rather than
introducing a new one, and it is the reason service state is *queried
live* from the supervisor rather than recorded at `up`: a keeper that
died must not leave `status` confidently reporting services that are no
longer running.

---

### Why a project can't grant a host path (`remove-manifest-filesystem`)

**Property that fails:** the workspace is the boundary, and a project manifest
must not grant ambient host directories or punch holes in baseline denials.

Allowing `devcroft.toml` to name arbitrary host paths (`[filesystem].allow` /
`read`) turned every checked-out repository manifest into a request for host
filesystem access, split trust guarantees across platforms (for example,
nonexistent grants being dropped by Landlock/Seatbelt or home-relative grants
failing under Seatbelt), and gave the false impression that `filesystem.deny`
could carve out subdirectories inside a granted directory (which Landlock
cannot enforce and never compiled).

Outside data that a sandbox needs must enter as a **versioned input** — an
immutable Git commit or a content digest fetched through a qualified provider's
locked inputs or declared dependency tree — not a raw host path in
`devcroft.toml`. The only manifest key that introduces a host filesystem grant is
`[ssh] forward_agent`, which resolves `SSH_AUTH_SOCK` from the caller's
environment rather than trusting a manifest-supplied path.

---

### Coreutils runtime extension (`add-runtime-coreutils-extension`, generation 4)

**Decision (2026-12-07):** Admit **17** of the 18 candidate uutils `0.13.0`
applets (`expr`, `nproc`, `base64`, `od`, `du`, `install`, `paste`, `comm`,
`fold`, `dd`, `truncate`, `printenv`, `whoami`, `kill`, `sha256sum`, `md5sum`,
`cksum`) into runtime generation `4` (`BASE_NAMES_REVISION = 2`, 56 uutils
applets total). **Reject `timeout`.**

**Basis and qualification:**
- **Recorded judgment (`add-own-userland` corpus Task 5.1 still open):**
  qualified against the D4 option list (`openspec/changes/add-runtime-coreutils-extension/design.md`)
  on **macOS arm64 (Seatbelt)** against GNU coreutils `9.12` (oracle) and
  `9.11` (`nix-probe-sample`). Linux `aarch64` qualification and Linux fleet
  `--host-root` / `--fleet-cpus` runs remain pending on a Linux host.
- **Release binary size delta (`cargo build --locked --release --bin devcroft`, macOS arm64):**
  - Baseline: `42,696,816` B unstripped / `35,147,984` B stripped (~33.52 MiB)
  - 18-crate trial: `44,488,016` B unstripped / `36,646,936` B stripped (`+1,498,952` B / `+1.43 MiB` stripped)
  - Final 17 admitted crates: `44,440,464` B unstripped (`+1,743,648` B) /
    `36,612,744` B stripped (**+1,464,760 B / +1.40 MiB**)
- **Dependency and licence delta (`scripts/gen-third-party-licenses.py`):**
  - `566` -> `599` dependencies (`+33` shipped; `128` -> `131` distinct texts).
  - Only `uucore 0.12.0` (`brush-builtins`) and `uucore 0.13.0` appear in
    `Cargo.lock`. All added licences are permissive (`MIT`, `Apache-2.0`,
    `CC0-1.0`, `MIT-0`, `BSD-2-Clause`, plus vendored upstream MIT `LICENSE` for
    `blake2b_simd 1.0.5` at `scripts/license-texts/blake2b_simd.txt`). Zero
    copyleft dependencies.

| Name | Decision | Oracle (`GNU 9.12`) & sandbox evidence (macOS arm64) |
|---|---|---|
| `expr`, `nproc`, `base64`, `du`, `install`, `paste`, `comm`, `fold`, `truncate`, `whoami`, `sha256sum`, `md5sum`, `cksum` | Admitted | Exact match across all D4 option rows; `whoami`=`devcroft`, `nproc`=`12` inside Seatbelt (`pixi` and `nix`) |
| `dd` | Admitted | Exact bytes, exit code, and `status=none` empty stderr; default rate summary differs only by elapsed timing |
| `od` | Admitted | `-An -tx1` exact; `-c` exact under `LC_ALL=C`, prints octal `0240..0377` under UTF-8 instead of GNU locale `isprint()` (published in `docs/base-runtime.md`, remedy: `coreutils`) |
| `printenv` | Admitted | `NAME` present/missing exact; under an empty `env -i` on macOS, Apple framework linkage injects `__CF_USER_TEXT_ENCODING` when unset (published in `docs/base-runtime.md`) |
| `kill` | Admitted | `-TERM PID`, `-0 PID`, `-l`, `-l 15`, `-l TERM` exact; serves callers that `exec` `kill` (`xargs kill`, Makefiles, `/bin/kill`, `env kill`) and leaves brush's `kill` builtin unchanged (`docs/known-gaps.md`) |
| `timeout` | **Rejected** | Failed Task 2.3 cancellation admission criterion (see below) |

**Why `timeout` was rejected (`Property that fails`):** cancelling a sandbox
session must leave no `timeout`, child, or descendant process alive, both when
`timeout` is the session's direct command and when it runs under a shell that
waits for it. Measured on macOS arm64 Seatbelt (`pixi` `runtime:gen-4`):
1. When `timeout` is the direct session command (Topology 1), both `SIGINT` and
   `SIGKILL` to `devcroft exec` leave `0` surviving processes after the keeper's
   2s grace escalation (`kill(-pgid, ...)` in `src/keeper/connection.rs`).
2. When a waiting shell wraps `timeout` (`sh -c 'timeout 60 sh -c "sleep ... & sleep ... & wait"; echo done'`,
   Topology 2), `timeout` calls `setpgid` into its own process group. After
   cancelling `devcroft exec` with `SIGINT` or `SIGKILL` (plus 4.5s wait past
   the 2s grace period), the outer shell dies, `timeout` is reparented to PID
   1, and all 4 processes (`timeout`, inner `sh`, and both `sleep` children)
   survive — and `devcroft exec` blocks waiting on the open stdio pipes. GNU
   `timeout 9.11` inside `nix` behaves identically under the same keeper
   implementation.

**Revisit if** keeper session cleanup tracks and terminates descendant process
groups created inside a session (cgroups on Linux / process-tree or session
tracking on macOS), after which `timeout` can be re-evaluated.

---

### Userland families: `grep`, `sed`, `find`, `xargs` (`add-own-userland` D6, generation 5)

**Decision (2026-12-07):** Admit `uu_grep = "=0.2.0"` (`grep`),
`sed = "=0.3.0"` (`sed`), and `findutils = "=0.11.0"` (`find`, `xargs`) into
runtime generation `5` (60 applets total; `BASE_NAMES_REVISION = 2` unchanged).
**Reject `diffutils` `0.6.0` (`diff`).**

**Basis and qualification (macOS arm64, Seatbelt):**
- **Recorded judgment (`add-own-userland` Task 5.2 / 5.3, corpus 5.1 still open):**
  qualified against GNU `gnugrep 3.12`, `gnused 4.10`, `findutils 4.11.0`, and
  `diffutils 3.12` from `/nix/store`. Linux `aarch64` qualification and
  `devenv-<agent>-sample` re-measurement (`5.4`) remain pending.
- **Release binary size delta (`cargo build --locked --release --bin devcroft`, macOS arm64):**
  - Generation 4: `44,440,464` B unstripped / `36,612,744` B stripped
  - Generation 5: `46,759,168` B unstripped (`+2,318,704` B vs gen-4) /
    `38,595,088` B stripped (**+1,982,344 B / +1.89 MiB vs gen-4**;
    `+3,447,104` B / `+3.29 MiB` vs gen-3 baseline)
- **Dependency, toolchain, and licence delta (`scripts/gen-third-party-licenses.py`):**
  - `599` -> `629` shipped dependencies (`+30`; `131` -> `145` distinct texts).
  - Pulls `uucore 0.10.0` (`uu_grep`) alongside `0.12.0` (`brush-builtins`,
    `sed`, `findutils`) and `0.13.0` (`uu_*` coreutils), plus `onig` /
    `onig_sys 69.9.3` (C Oniguruma build via `cc` for `uu_grep` and
    `findutils`) — explicitly accepted by the owner.
  - All added licences are permissive or disjunctive permissive (`MIT`,
    `Apache-2.0`, `Unicode-3.0`, `Unlicense`, plus upstream MIT text vendored
    for `difflib 0.4.0` at `scripts/license-texts/difflib.txt`). Zero pure
    copyleft dependencies.

| Family / Crate | Decision | Entry point & caveats | GNU oracle (macOS arm64) & Seatbelt witness |
|---|---|---|---|
| `sed` (`sed 0.3.0`) | Admitted | `sed::sed::uumain` (`uucore 0.12.0`, pure Rust) | **8/8 pass:** `s///`, `s///g`, `-n 2,3p`, `-e`, `-E`, `/pat/d`, BRE `\(foo\)\1`, `-i`; `pixi` `runtime:gen-5:` + `nix` `closure:` |
| `find`, `xargs` (`findutils 0.11.0`) | Admitted | `find_main` & `xargs_main` (UTF-8 `&[&str]`, `uucore 0.12.0`, `onig_sys`) | **`find` 13/13 pass** (`-name`, `-iname`, `-type`, `-maxdepth`/`-mindepth`, `-path`, `-not`, `-o`, `-print0`, `-exec ;/+`, `-delete`); **`xargs` 6/6 pass** (`bare`, `-0`, `-n`, `-I {}`, `-r`, `-P 2`); `pixi` `runtime:gen-5:` + `nix` `closure:` |
| `grep` (`uu_grep 0.2.0`) | Admitted | `uu_grep::uumain` (`uucore 0.10.0`, `onig_sys`) | **18/18 pass:** bare, `0`/`1`/`2`, `-i`, `-v`, `-n`, `-c`, `-l`, `-q`, `-o`, `-E`, `-F`, `-r`, `-H`/`-h`, `-A`/`-B`/`-C`, `-e`; `pixi` `runtime:gen-5:` + `nix` `closure:` |
| `diff` (`diffutils 0.6.0`) | **Rejected** | `diffutilslib` does not expose `diff::main` (CLI lives only in binary `src/main.rs`) | **5/8:** identical, normal, `-u`, `-q`, missing file pass; **`-w`, `-r`, `-ruN` all fail with `exit 2: unrecognized option`** |

**Why `diffutils 0.6.0` was rejected:** it fails on common recursive/whitespace
options (`-r`, `-N`, `-w`) and does not export a CLI entry point in its
library target (`src/lib.rs`). Revisit if upstream exposes a library entry
point and supports `-r`/`-N`/`-w`.

---

### Opt-in non-executable `host:macos-sdk` for pixi (`add-pixi-macos-sdkroot`)

**Decision (2026-12-07):** Add `[env.pixi] macos_sdk = false | true | "<ver>"`
(disabled by default; refused at layer `config`, exit 2, on non-macOS hosts or
non-`pixi` providers) to resolve a verified canonical `SDKs/MacOSX*.sdk`
directory on the host and grant it read-only and non-executable (`Origin::HostMacosSdk`,
rendered as `host:macos-sdk (no-exec)`), setting `SDKROOT` and
`CONDA_BUILD_SYSROOT` when unset.

**Why a data-only `host:macos-sdk` exception is safe and why Seatbelt needs an explicit deny:**
- Native C/C++/Rust/macOS builds inside `provider = "pixi"` still use a
  provider-installed compiler (`clang`, `rustc` inside `~/.local/share/devcroft-artifacts/pixi/`)
  that links Apple system headers and `.tbd` stubs (`MacOSX*.sdk`). Neither
  `/Library/Developer/CommandLineTools` nor `/usr/bin` is granted: host tools
  such as `/usr/bin/clang` and CLT `clang` remain denied.
- Measured on macOS arm64 with `nono 0.82.0`: `nono::sandbox::macos::generate_profile`
  now emits `(allow process-exec* (...))` for every `Read` capability in
  `caps.fs_capabilities()` *before* appending `platform_rules()`. Under
  Seatbelt's last-rule-wins rule order, simply omitting an allow rule inside
  `scope_exec_to_read_grants` left executables inside a `Read` capability
  runnable. devcroft therefore emits explicit equal-specificity
  `(deny process-exec* (subpath "..."))` rules after `allow` rules for every
  `filesystem_read_noexec` grant, verified to allow reading `SDKSettings.json`
  while refusing execution of scripts and copied Mach-O binaries inside the SDK
  with `EPERM`.
- Revisit if Conda distributes an open-source Apple SDK sysroot archive with a
  clean redistributable license under `conda-forge`.

---

### Deferred: WASM plugins that compute an agent recipe

**Considered (2026-12-13), while `add-claude-agent-recipe` needed a variable
set to the session's temp directory:** a WASM plugin per agent that decides
its grants, hosts and launch variables at `up`, signed by devcroft.

**Not taken now, because four properties fail when a plugin decides at run
time:**

- **Inspectable policy.** A recipe's request is readable before anything
  runs (`system_data = ["icu"]` renders as `/usr/share/icu  agent:<recipe>`).
  A reviewer of a plugin reads code, not the grants it will produce.
- **`recipe_digest` is the agent's authority.** Recreation is not an upgrade
  (`add-agent-packages`): the digest covers the resolved recipe. Output that
  can differ by host, network or time would let one recipe version produce
  two policies.
- **The proto gate (`add-proto-provider` P2).** A plugin that derives what to
  fetch at install time bounds *what* is accepted by checksum, not *where* it
  connects or what it runs. The same holds for an agent plugin.
- **A signature proves provenance, not the review.** It would also split the
  trust path: user recipes, which pass the same validation as embedded ones
  today, would need an unsigned or third-party-signed route, plus key
  rotation and revocation.

The need that prompted it fits a closed vocabulary: `system_data` names host
data, `temp_env` names variables the keeper points at `TMPDIR`. Two cases
don't justify a WASM runtime host-side.

**Revisit when** several agents need things a closed list can't express.
The shape that keeps the properties above is a plugin as a **pure function
that emits a declarative recipe**: no host imports (no network, filesystem
or clock), run when recipes are generated or at most once at `up`, its
output validated like any recipe and recorded in `recipe_digest`, `Meta` and
`policy --render`, and its signature covering the plugin's bytes. That is
its own OpenSpec change.

---

### Deferred: embedded recipes for Aider and Antigravity

**Considered (2026-12-13), with `add-agent-recipe-matrix`, which pins a
recipe for each agent measured in a closure sample:** recipes for Aider and
Antigravity alongside the others.

**Not taken now, because the property each needs fails:**

- **Aider: a self-contained, verified artifact.** A recipe pins files a
  vendor publishes with a digest and runs them from a read-only object
  (`add-agent-packages`). Aider is a Python application installed from
  dozens of wheels; it publishes no self-contained release. A recipe would
  need a Python runtime plus a resolved, hashed wheel set, a new artifact
  shape with its own install step, which `add-agent-packages` keeps out
  (no install scripts).
- **Antigravity: a platform that can run it.** It needs
  `network.loopback = "any"`, which is Linux-only, so it can't run on
  `macos-arm64`, the one platform the change measures.

**Revisit when** Aider ships a standalone build (a PyInstaller-style
binary or a relocatable bundle with published digests), or a recipe shape for
a pinned interpreter plus a lockfile of hashed wheels exists; and for
Antigravity, when a Linux host is measured, or macOS gets a loopback mode
it can use.

**Re-measured 2026-12-23 with agy 1.6.3:** the artifact half has changed.
`google-antigravity/antigravity-cli` publishes each release on GitHub with an
asset digest for each platform; the macOS arm64 archive holds one thin arm64
binary signed Developer ID with the hardened runtime and no entitlements, so
a recipe would re-sign it ad-hoc. The platform half hasn't changed: through
`agent run` from a user recipe on macOS 27.3, its language server's bind on
`127.0.0.1:0` was refused, and it has no flag or setting for the port
([known gap](known-gaps.md#networkloopback--any-is-linux-only)). It also
needs `GODEBUG=netdns=go` to resolve `localhost` there.

---

### Rejected: an FSKit file system in place of the macOS exec redirect

**Considered (2026-12-17), while a hardened agent loses the redirect
library:** an FSKit module that presents the sandbox's own `/bin`,
`/usr/bin` and `/tmp`, so no library has to reach the process and dyld's
handling of `DYLD_*` stops mattering.

**Rejected, because the properties it needs fail on macOS:**

- **A view for one process tree.** macOS has no mount namespace. An FSKit
  mount is visible to every process on the host, so a mount over `/bin`
  would change the host for every program, not the sandbox's view.
- **Covering a system path without root.** In xnu's `prepare_coveredvp`
  (`vfs_syscalls.c`, read in Apple's published source), a caller other than
  root must own the directory a mount covers, so a user can't cover `/bin`,
  `/usr/bin` or `/private/tmp`. Those mounts are also forced `nosuid` and
  `nodev`. `/bin` and `/usr/bin` are on the sealed system volume as well.
- **A private root instead.** `chroot(2)` needs root (`suser`). Inferred
  from xnu's `vm_unix.c`, not tested: the kernel maps the dyld shared cache
  only from a SIP-restricted file under the process's root, so a program
  under an FSKit root would most likely not start, and `libSystem` isn't on
  disk to copy.
- **Kernel bind mounts.** `bindfs` and `nullfs` require Apple-private
  entitlements (`com.apple.private.bindfs-allow`,
  `com.apple.private.nullfs_allow`).
- **Delivery.** An FSKit module is an app extension inside a signed app,
  which the user enables in System Settings. `cargo install` can't deliver
  one, and the process tier needs no external component. Reported but not
  verified here: the module's entitlement needs a provisioning profile.
  Apple's developer support describes FSKit's read and write path as slow
  (Developer Forums thread 799283).

`add-macos-exec-redirect` rejected a private root with a passthrough file
system on the same grounds. For a hardened agent, see
`add-agent-adhoc-resign` and the
[known gap](known-gaps.md#on-macos-absolute-paths-are-redirected-and-some-programs-lose-the-redirect).

**Revisit when** macOS can show one process tree its own view of a system
path without root: a per-process mount namespace, or an FSKit mount scoped
to a process tree.

### Rejected: devcroft's shell as an agent's `bash`

**Considered (2026-12-19), because Claude Code needs a `bash` or `zsh` and a
mise or pixi project may have neither:** a link named `bash` to devcroft's
runtime shell (brush), outside `PATH`, that only the agent is given.

**Rejected, because it reports failures as successes.** Through the Bash tool
of Claude Code 2.1.332, with GNU bash 5.3 as the control:

- `cmd & wait $!` returned 0 when `cmd` had failed, since `$!` is empty.
- `kill $pid; wait $pid` hung until the tool's timeout.
- A background subshell that outlived the command never finished, with no error.

An agent that runs tests in the background would read a failure as a pass, and a
notice at `up` doesn't reach the model. So `up` uses the project's `bash` or
refuses the agent (`add-agent-bash-shell`, which has the measurements).

**Revisit when** a `brush-core` release passes those cases. `brush-core` 0.6.0
was the newest at the time. A pinned GNU bash that devcroft ships would also
work. It adds a GPL binary to build and update per platform, so it needs a
change of its own.
