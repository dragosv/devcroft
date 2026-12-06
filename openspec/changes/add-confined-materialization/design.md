## Context

mise and pixi are devcroft's artifact-tier providers. Each materializes an
immutable object in a shared store (`src/provider/artifacts.rs`), keyed by
recipe and referenced from each sandbox's `Meta`. Today both installers run
**on the host, unconfined**, at `up`:

- `src/provider/mise.rs` (`ADAPTER = "mise-http-2"`) runs `mise install
  --locked` on a derived, tools-only definition with an isolated environment.
- `src/provider/pixi.rs` (`ADAPTER = "pixi-conda-1"`) runs `pixi install
  --locked` the same way.

That is safe only while installation executes nothing it downloaded, so each
provider admits only the backends measured to be inert:

- mise admits `http:` only. Its core backends run the new runtime during
  install (Group 0, `add-mise-provider/evidence/`).
- pixi admits Conda only. Installing a PyPI wheel ran the environment's
  interpreter, an sdist runs its build backend, and Conda post-link scripts
  are refused.
- pixi also accepts only two public hosts, because the macOS binary consults
  the keychain whatever `HOME` says.

Confined provisioning (`sandbox-provisioning`) already runs project
activation scripts in a process that restricts itself before running
anything (`provision_main`, `self_restrict`). That process's egress goes
through a proxy of its own, allowing only `[provisioning.network] allow`.
Failures are attributed to what the policy refused
(`src/lifecycle/attribution.rs`). This change puts the installers in that
kind of process.

## Goals / Non-Goals

**Goals:**

- Nothing an installer downloads runs outside a boundary. This replaces "the
  installer runs nothing it downloaded", which is what limits both providers
  today.
- Admit every mise backend and every pixi dependency kind. Admit authenticated
  channels without reading a stored credential of the caller.
- Keep the store's guarantees: objects are immutable, shared by recipe and
  reclaimed under the store lock, and a confined installer can produce only
  its own object.
- Report how strongly each tool is pinned, and never call version-only pinning
  "artifact" without saying so.
- Admit x64 macOS, x64 glibc Linux and musl Linux, each only after a real
  qualification row passes.

**Non-Goals:**

- **`mise run` and `pixi run` inside a sandbox.** Both need the host's
  provider binary in every session, which the standard runtime never grants.
  The binary runs only during materialization. Tasks stay unavailable inside,
  and `doctor` says so.
- **mise `[env]` beyond today's admitted subset.** `[env]` already runs
  confined, rendered by devcroft. Handing it to mise itself (templates,
  `_.python.venv`, plugin env) is a separate change.
- **Closure-tier claims.** Both providers stay artifact tier. Packages link
  against the host's loader and libc.
- **New isolation strength.** Materialization gets the same boundary as
  provisioning: accident protection on a shared kernel
  (`docs/threat-model.md`).

## Decisions

### C1. Materialization is its own confined context, not provisioning's

The installer runs in a new process kind, `__materialize`, built like
`__provision`. It is a re-exec of devcroft that applies a capability plan with
`self_restrict` before it runs the installer, and relays egress to a proxy
started for it. It gets a policy of its own, `policy.for_materialization()`,
rather than the activation script's. The two run different code with
different authority:

- The installer writes the object.
- The activation script runs project code against the finished object, and
  writes nothing to the store.

`policy --render` shows it as a third context, after runtime and
provisioning.

For pixi, `pixi shell-hook` runs confined on every `up`, under the same
policy, because its text depends on which project activation scripts exist.
Its output goes to a file in the object's root, and the prefix stays sealed.
pixi's package cache lives inside the object, since the installer writes
nothing else; pixi hard-links packages from it into the prefix, which
sealing admits because every link is inside the object.

For mise, the environment capture runs confined too: `mise env --json`
runs in a second `__materialize` process under the same policy, right after
`mise install --locked`, and its output is kept with the object as
`env.json`. It depends only on the object, so a later `up` reads it rather
than running mise. Host-side, mise runs only `--version`, with an empty
configuration. The installer's output goes to the sandbox's log, which `up`
truncates before resolution, so `devcroft logs` shows it after a success
as well as after a failure.

*Alternative considered:* running the installer inside the provisioning
process. Rejected, because the activation script would then inherit write
access to the object it is about to activate.

### C2. Filesystem: write one staging directory, read only what installing needs

The materialization policy grants:

- **Write:**
  - the staging directory: the object being built, at its final path
    `store/<provider>/<object-id>/` and unpublished until its receipt exists
    (C4). It holds the installed content, the installer's isolated `HOME`,
    its cache and its state directories;
  - a scoped `TMPDIR`.
- **Read:**
  - the staged byte copies of the project inputs (the derived mise
    definition and lock; the pixi manifest, lock and project configuration);
  - the host provider binary, resolved and recorded at `up` (origin
    `provider:<name>`);
  - devcroft's runtime and shell;
  - the host loader and libc family, the same grants the runtime gets;
  - host files an installer measurably needs, named per provider and
    platform with origin `provider:<name>`: pixi's `/usr/bin/codesign` on
    macOS, which re-signs every Mach-O file it links (measured at task 3.1;
    the install fails without it). Never a session's;
  - on Linux, the host's system CA bundle with origin `trust-store`, named
    in `SSL_CERT_FILE`, as a session gets it. pixi is a static binary that
    loads the system's roots and panics without them (measured at task
    3.1);
  - **only if the lock has editable or path dependencies:** the project
    directory, read-only (C5).
- **Never granted:**
  - the user's home, other store objects, other staging directories, `/usr/bin`
    and the host's `PATH`;
  - on macOS, the keychain, where the installer can read one. That differs
    by installer (measured, `evidence/confined-install-macos-arm64.json`):
    - **pixi** links the macOS keychain store, and its TLS doesn't need the
      security services. Seatbelt denies the `mach-lookup` names of
      `com.apple.SecurityServer`, `com.apple.securityd`, `com.apple.secd`
      and `com.apple.security.agent`, so the keychain can't be reached
      rather than merely ignored.
    - **mise** checks certificates through Security.framework. Denying
      `SecurityServer` or `trustd` breaks every download, and
      `SSL_CERT_FILE` doesn't change that. `nono` denies `SecurityServer`,
      `securityd`, `keychaind`, `secd` and `security.agent` in every
      profile, so mise's policy re-allows `com.apple.SecurityServer` alone,
      as a rendered `mach_lookup.allow` rule with origin
      `materialization:mise`, and denies `secd` and `security.agent`
      explicitly. Measured at implementation (task 2.1): with that one
      name re-allowed, a locked `http:` install over TLS succeeds. mise links no keychain store. Its credential sources are
      environment variables, files under `HOME` and an external `keyring`
      command, and the policy removes all three. That is re-checked for
      each qualified mise version.

*Alternative considered:* granting the whole store read-write and trusting
the installer to touch only its object. Rejected, because one confined
install could then rewrite objects that other sandboxes run.

### C3. Network: hosts derived from the lock, plus each backend's measured hosts

The materialization proxy allows:

1. **Every host named by a URL in the selected lock entries**, with origin
   `materialization:<provider>`.
2. **A fixed, measured host list per backend** for downloads the lock doesn't
   name. These come from Group 0, have origin
   `materialization:<provider>:<backend>`, and are listed in `policy --render`.
   Measured on macOS ARM64 so far:
   - `release-assets.githubusercontent.com` for every GitHub-hosted
     download, through the release redirect;
   - `api.github.com` for `ubi:` and `spm:`;
   - `registry.npmjs.org` for `npm:`;
   - `proxy.golang.org` and `sum.golang.org` for `go:`;
   - `pypi.org` for pixi's sdist and editable builds, whose build
     dependencies the lock doesn't pin.

   Unauthenticated `api.github.com` allows 60 requests per hour per address,
   and a run failed on that limit. A `[[credentials.broker]]` entry for it
   helps only if the backend's API base URL can be pointed at the broker's
   endpoint (C6), which is measured in task 2.6.
3. **The hosts of any `[[credentials.broker]]` entry the lock needs** (C6).

Nothing else is reachable, and `[provisioning.network] allow` doesn't apply.
A host the installer needs but isn't allowed fails with that host named, like
a provisioning denial. Materialization egress never carries into sessions,
the same invariant provisioning has.

On Linux the process gets the route-less network namespace and reaches only
the proxy, through its relay. On macOS Seatbelt confines it to the proxy port.

*Alternative considered:* a user key, `[materialization.network] allow`.
Deferred. The derived list is deterministic and inspectable, and a key can be
added later if Group 0 finds a backend whose hosts can't be derived.

### C4. Sealing: the host side verifies, then publishes

The object is built in place, at its final path, because an installed
prefix can't be moved: Conda's prefix replacement writes the prefix's
absolute path into scripts and binaries at install time, and both providers
already build in place for that reason. So publication is the receipt, not a
rename of the directory. An object without `complete.sha256` is unpublished,
whatever else it holds: no sandbox references it, and the next `up` removes
and rebuilds it.

When the installer exits 0, the host side checks the installed content (the
pixi prefix, mise's `data/installs`), holding the object's exclusive lock:

- **No escaping links:** no symlink resolves outside the content, or to
  nothing.
- **No special files:** no setuid or setgid bits, no device nodes, FIFOs or
  sockets.
- **No shared inodes:** a hard-linked file is admitted only when every link
  is inside the object, such as a package cache kept in the object.
  Otherwise a write elsewhere would change a published file.
- **No writes elsewhere:** the staged lock and manifest copies are
  byte-identical to the inputs.

Then it removes write permission from the content, digests it, writes
`complete.pending` and renames it to `complete.sha256`. That rename is the
atomic publication. A failed or partial install never becomes visible. On
failure, the object is removed and the attributed error is reported.
Removing an object, at a failure or in `rm`'s sweep, restores write
permission first, since a read-only directory's entries can't be unlinked.

The rest of the object stays writable host-side, for the provider's own
bookkeeping after publication (pixi's script placeholders). Sandboxes are
granted the content alone.

Because the installer runs confined, there's no "executes nothing it
downloaded" requirement. A tool may run its own post-install step, and a
Conda package may run its post-link script. What it can affect is limited
to its own staging directory and the allowed hosts.

### C5. Object identity

The object ID hashes:

- the adapter version, bumped to `mise-confined-1` and `pixi-confined-1`;
- the staged inputs;
- the target;
- the installer binary's version.

An object is shared by recipe as today, with one exception. When the lock has
editable, path or VCS-in-tree dependencies (pixi's default
`pyproject.toml` layout, or a mise tool installed from a local path), the
canonical project root is also hashed in. That object then belongs to one
project, because it references that project's files. The project directory is
granted read-only, and writes go to the object, never into the project.

pixi resolves an in-tree path (`path = "."`) against the manifest, which is
the copy staged in the object. So the project's top-level entries are linked
into the object for the build, read through the project's read-only grant,
and removed after. The editable install's `.pth` and `direct_url.json` are
then rewritten to name the project, so a session imports from the project
itself (measured at task 3.2). On Linux, pixi gets the host's glibc version
in `CONDA_OVERRIDE_GLIBC`, read host-side, since the boundary hides the libc
it would probe.

*Alternative considered:* installing editable packages per sandbox, in a
separate layer after sealing. Rejected for now, because it splits one
environment across two places for `policy --render` and staleness to track.

### C6. Credentials come from the broker, never from storage

- **Isolation:** the installer gets an empty `HOME`, an allowlisted
  environment with no `*_TOKEN`, `NETRC` or `PIP_*`/`UV_*` credential
  variables, and no keychain (C2). No stored credential of the caller can
  reach it.
- **Authenticated hosts:** a channel, index or registry that needs
  authentication uses an existing `[[credentials.broker]]` entry from the user
  configuration, selected when its host is one the materialization reaches.
  The materialization proxy serves it as the session proxy does
  (`add-agent-workload` 4b): a route at
  `http://127.0.0.1:<port>/broker<N>` that forwards to `https://<host>` and
  injects the header. The installer holds a placeholder and the endpoint,
  never the value, and the proxy logs failures as `requested=`.
- **The credential is injected only on that route.** A `CONNECT` tunnel to
  the host carries none, because the proxy does no TLS interception, and
  that stays off. So an installer that fetches `https://<host>/…` from its
  lock gets no credential. The provider points it at the endpoint through
  the installer's own setting, without changing the lock: pixi's `mirrors`,
  mise's `url_replacements`, or a backend's API base URL. Which settings
  work, and whether the installer then still verifies the lock's checksums,
  is measured per provider (tasks 2.6 and 3.5). A host whose installer has
  no such setting can't be brokered, and fails with that named.
- **Measured (tasks 2.6, 3.5, `evidence/broker-routing-macos-arm64.json`):**
  - **Admission:** a route admits a request only when the broker's header
    carries the session token (a leading `Bearer ` stripped). So the
    installer must present it as well as reach the endpoint.
  - **pixi:** does both. Each brokered channel becomes a mirror pointing at
    the endpoint, and rattler's auth file sends `Authorization: Bearer` with
    the token. The broker takes `header = "authorization"` and no
    placeholder.
  - **Placeholders:** `__materialize` renders the endpoint and token
    placeholders once its proxy runs, and restores them after, so what is
    sealed carries no port or token.
  - **mise:** sends no header on a download, so a lock reaching a brokered
    host is refused by name.
- **Unauthenticated failures:** a host that answers 401 or 403 without a
  broker fails with a hint naming `[[credentials.broker]]`.

### C7. Pin levels are measured per backend and reported

Each backend is classified in Group 0 by what `mise.lock` or `pixi.lock`
records:

- **`bytes`:** URL and checksum for every artifact installed, transitive ones
  included. Examples: `http:`, `aqua:`, `github:`, `conda:`, pixi Conda, and
  pixi PyPI with hashes.
- **`version`:** the lock pins the tool's version, but the installer resolves
  transitive dependencies at install time. This is expected for `npm:`,
  `cargo:` without `--locked` data, `gem:`, `go:` and plugin backends, to be
  confirmed.

A `bytes` tool keeps the artifact guarantee unchanged. A `version` tool is
admitted, and `up` prints exactly one warning that:

- names every such tool;
- gives the reason: its dependencies aren't pinned by the lock;
- gives the fallback: the object is reused until the lock changes or
  `up --recreate`.

`status` and `policy --render` show the pin level per tool. This follows the
"degraded capabilities are surfaced" invariant, and avoids a third guarantee
tier.

*Alternative considered:* refusing `version` backends. Rejected, because it
would keep support partial, and the owner asked for full support
(2026-12-04). A visible degraded state is the project's existing answer to
that trade. The owner can still choose to refuse them, which drops those
backends without changing any other decision here.

### C8. Targets are admitted by qualification row

x64 macOS, x64 glibc Linux and musl Linux stay refused until each has a CI
row in which:

- a real project materializes confined;
- a build passes in the sandbox;
- a sentinel shows nothing ran on the host.

Admission is a per-target list in code. `doctor` reports an unqualified
target by name.

### C9. Failure attribution and the error contract

A materialization failure is layer `provider`, exit code 3. It reuses
provisioning's attribution, so a denied path or host is named with the rule
that decided it. The installer's output goes to the sandbox's log, and the
message points to `devcroft logs`.

## Risks / Trade-offs

- **[Measured, resolved by owner decision 2026-12-06] Installers that run
  `bash` by name.** devcroft's runtime has no `bash` in sessions, by design.
  Measured:
  - pixi, before any PyPI install, activates the environment through
    rattler's activator, which runs `bash` by name. The activation script
    then runs `/bin/sh` and `/usr/bin/env` by path.
  - mise's core `node` wrote its own `bin/npm`, a `#!/usr/bin/env bash`
    wrapper. It sits in the installed tool, so it reaches sessions.
  - The runtime's `env` has no option bug: "use -[v]S to pass options in
    shebang lines" is only the hint it prints after "No such file or
    directory".

  → The confined installer's runtime has a `bash` link to the runtime's
  shell, which turns posix mode off under that name and accepts
  `--noprofile`, `--norc` and `--posix`. Its namespace maps `/bin/bash` to
  it. Sessions are unchanged.

  pixi is signed with the hardened runtime, so macOS strips the redirect
  library from it and from its children. When a runtime applet starts
  without the library but with `DEVCROFT_REDIRECT_RESTORE`, which only an
  installer gets, it restores the library and re-executes itself once. So
  the activation script's `/bin/sh` and `/usr/bin/env` resolve to the
  runtime's, not the host's.

  mise runs with `MISE_NODE_NPM_SHIM=false`, so `npm` is node's own
  `#!/usr/bin/env node` script and runs in sessions (`ADAPTER` is
  `mise-confined-2`).

  If a real `postinstall` or sdist hits something the runtime shell lacks,
  the fallback is a pinned `bash` for installers only.
- **[Risk] A backend needs a host or path that can't be derived** (a plugin
  that fetches from an arbitrary URL). → It fails closed with the host named,
  and Group 0 records it. If it's common, a user allow key is added (C3).
- **[Measured] macOS keychain denial breaks mise's TLS.** pixi is unaffected.
  mise keeps `SecurityServer` and `trustd`, and relies on linking no keychain
  store (C2). → If a mise release adds a keychain credential source, it isn't
  qualified until that source is disabled or denied.
- **[Risk] A host can be brokered only through an installer setting.** The
  proxy does no TLS interception, so a brokered credential never reaches a
  `CONNECT` tunnel (C6). → Each provider sets its installer's mirror
  or base-URL setting per needed broker, measured in tasks 2.6 and 3.5, and
  a host without one fails with that named.
- **[Risk] A source build needs a compiler the environment doesn't declare**
  (`cargo:` without `rust`, a pixi sdist without a C compiler). → It fails
  inside the boundary, with the missing tool named. The host's `cc` is never
  granted.
- **[Trade-off] Project-keyed objects aren't shared across projects.** Two
  checkouts of one project with editable dependencies each build their own
  object.
- **[Trade-off] `version`-pinned tools are admitted.** Two `up`s at different
  times can install different transitive dependencies. The warning and
  `status` say so.
- **[Risk] Slower cold `up`**, because of the extra re-exec and proxy. →
  Measured in Group 0. Warm `up` is unchanged, since objects are reused.

## Migration Plan

- The adapter version bump changes every object ID, so existing mise and pixi
  sandboxes are stale at their next `up` and say so. `up --recreate`
  materializes them confined. The old objects are reclaimed by the next
  `rm` sweep once nothing references them.
- **Rollback:** reverting the change restores the old adapters. Objects made
  under the new adapters are never referenced and get swept.

## Open Questions

- Which backends are `bytes` and which `version` (C7), for the qualified mise
  and pixi versions. Decided by Group 0, not here.
- Whether mise plugin backends (`asdf:`, `vfox:`) need the plugin repository
  as an extra allowed host when it isn't in the lock. Measured in Group 0.
- Whether a confined `mise install` needs the GitHub API for any locked
  backend, and therefore `api.github.com` with a broker for rate limits.
- Which installer settings route an authenticated host through a broker's
  endpoint while the lock stays byte-identical and its checksums are still
  verified (C6).
