## Context

`add-vm-project-runtime` designed a VM path whose environment is prepared from
the project's provider inside a preparation VM (R3) and whose authority is the
project's requests intersected with user grants (R4). The `microvm` branch
implements the pieces as library modules (`preparation.rs`, `publication.rs`,
`authority.rs`, `proxy_channel.rs`, `credentials.rs`), but the CLI path,
`up_vm_instance` in `src/vm/cli_runtime.rs`, does not call them. It boots a
trusted bundle, attaches the bundle's fixed workload image as the toolchain,
copies the project in with `runtime sync-in`, and starts the host egress proxy
with the manifest's `network.allow`.

Native resolves the environment once at `up` from the provider's lock, picks the
shell in a fixed order (environment `PATH` inside a grant, closure requisites,
devcroft's runtime `sh`), resolves the base userland provider-first with
devcroft's uutils/brush runtime as the floor, and records per-name provenance
(`docs/base-runtime.md`).

The owner decided on 2026-11-28 that the branch does not merge until VM mode
offers what native offers for the same `devcroft.toml`. The adversarial review of
the same day is the checklist; each finding maps to a requirement in this
change's specs.

## Goals / Non-Goals

**Goals:**

- One `devcroft.toml` gives the same provider environment, shell, base userland
  and provenance record natively and in a VM, differing only in target system.
- What `policy --render` shows for a VM is what the proxy, helper and guest get.
- No project-controlled key moves host secrets in, or host-executed files out.
- The workspace, HOME and TEMP are the native ones, shared live into the guest.
- A user can find, start, diagnose and understand VM mode from `USAGE`, `doctor`
  and the docs.

**Non-Goals:**

- Running Darwin providers (`swift`) in a Linux guest. They stay native-only.
- Native Linux or x86-64 rows. They stay unsupported per the 2026-11-26 decision.
- Hostile-project claims. VM mode stays opt-in and accident-protection framed
  until `add-vm-project-runtime` R7 ships.
- Changing native behavior, except where shared code is extracted.

## Decisions

### D1 — One environment resolver, run for the guest target

Native capture (`provider::*`, `capture::store_grants`, `src/shell.rs`, base-name
provenance) becomes target-parameterized code that runs inside the preparation
VM for `aarch64-linux`. Its output is the same captured profile native records,
plus an immutable disk published through `publication.rs` under the project's
namespace. For the closure-tier providers (`nix`, `flox`, `devbox`, `devenv`) the
disk holds the closure, mounted read-only at the same store path native uses. For
the artifact-tier providers (`mise`, `pixi`) it holds the provider's install for
the Linux target, mounted read-only where the captured profile expects it, and
the instance keeps the `artifact` guarantee label. The tooling layer isn't
resolved for the guest: `remove-tooling-layer` retires it for every backend
(owner decision, 2026-12-04), so `up --vm` refuses it by name. `swift` stays
native-only.

Alternative: keep the bundle's workload image and document it. Rejected: it
breaks the product's core promise and the owner's merge gate.

Alternative: resolve on the host and copy the closure in. Rejected: R3 keeps
provider evaluation inside the boundary, and host resolution would need host
Nix tooling the VM path promised not to require.

### D2 — devcroft's runtime ships in the guest at the host's generation

The guest image carries a `linux-arm64` build of devcroft's multi-call runtime
(uutils and brush) at the generation the host binary records. The guest keeper is
already built from `src/keeper`; the runtime links into the same guest binary.
Shell and userland resolution in the guest then use the native order unchanged.
The guest image's own base (busybox in the experiment) is not on a session's
`PATH` and is not a resolution candidate.

Alternative: let the provider supply everything. Rejected: native guarantees a
floor for environments without a shell (mise, pixi), and parity needs the same
floor.

### D3 — Authority is compiled once and consumed everywhere

`up --vm` compiles `CompiledVmAuthority` from the project's requests, user grants
from `RuntimeGrantStore` and the exploration profile. The proxy allowlist,
broker routes, delivered environment values and launch record are derived from
that one value, and `policy --render` renders it. `render_vm_policy_plan` no
longer builds a grant set out of the requests. A request without a grant is
rendered as refused, and its refusal names the grant command.

User grants gain egress hosts and forwarded names, bound to project identity and
definition hash, so a changed manifest re-asks.

### D4 — Host values reach a guest only by user grant

`[env] forward` and host-referencing `[env.vars]` are requests. Without a grant
they are refused and named at `up`. Every delivered host-sourced value is listed,
not only `[credentials] env`.

### D5 — The guest's host write access equals native's

With a shared workspace there is no transfer step to filter. Instead the guest
can write to exactly the host directories a native sandbox can write: the
project root, the sandbox's HOME and its scratch directory. The helper's
Seatbelt profile grants those three and nothing else of the host filesystem, and
a test proves a fourth host path is unreachable from guest root. A guest that
rewrites `devcroft.toml` or a hook in the checkout has the reach a native
sandbox has, and the threat model says so in the same words for both runtimes.
`runtime sync-in`, `sync-out` and `up --sync` are removed.

### D9 — Manifest approval gates credentials; the helper protects the paths

`devcroft trust` and `runtime grant` answer different questions, and VM mode needs
both. `runtime grant` accepts what the project asks for (hosts, forwarded names).
`devcroft trust` says that the user's own credentials may enter this checkout. So
an untrusted checkout still starts in a VM, without credentials or brokers.

Unlike native, an untrusted `nix` project is not refused. Native refuses because
the flake is evaluated on the host; here it is evaluated in the preparation VM.
In that VM `devcroft.toml` is read-only rather than hidden, because Nix copies the
project's files into the store.

The helper's Seatbelt profile enforces the protected paths. Alternative rejected:
read-only bind mounts made by guest init. The host volume is case-insensitive and
the guest's path lookup is not, so `.git/CONFIG` would reach the same file past
the mount. Landlock cannot subtract a path from a granted directory, so a Linux
helper refuses a launch record that has protected paths.

### D6 — Workspace, HOME and TEMP are shared through virtio-fs (owner decision)

The owner chose, on 2026-11-28, to share these three host directories into the
guest through libkrun's `virtio-fs` device, reversing the 2026-11-26 premise of
private ext4 disks without `virtio-fs` for them (`docs/decisions.md`):

| Host directory | Guest path | Environment |
|---|---|---|
| project root | the same absolute path as on the host | session working directory |
| `<project>/.devcroft/<name>/home` | the same absolute path | `HOME` |
| the sandbox's 0700 scratch directory under `/private/tmp/dc-<uid>` | the same absolute path | `TMPDIR`, `TMP`, `TEMP` |

Using the host's absolute paths keeps every path the provider captured, every
path a tool writes into a config file, and every path a user copies from a
session valid on both sides, as natively. The guest's system state (`/etc`,
`/var`, the store mount, devcroft's runtime) stays on its private and read-only
disks.

The share is new host attack surface: the VMM serves FUSE requests from the
guest in userspace. It is qualified before the merge gate: small-file build
performance against the accepted thresholds, case-insensitive host versus Linux
semantics, uid and mode mapping, symlinks that point outside a share, file
change notification, and helper or guest crash during writes.

Alternatives considered and recorded: a private guest workspace with three-way
transfer (keeps the qualified boundary, but not live), a guest workspace as
source of truth, and a read-only share with private guest writes. They lose the
native parity the owner asked for.

### D7 — One instance lookup, not per-command branching

A single resolver returns `Instance::Native` or `Instance::Vm` for a name, and
commands match on it. `cli_runtime.rs` splits into lifecycle, authority, workspace
and rendering modules. This removes the repeated `load_vm_instance` checks in
`src/bin/devcroft.rs` and makes a new command handle both runtimes by
construction.

### D8 — CLI spelling

`--runtime <process|vm>` is the documented flag, using the docs' term for the
native path. `--vm` stays as a listed alias. `native` is accepted as an alias of
`process` during the opt-in period. Commands regroup by purpose: `runtime grant
…` for grants, `runtime bundle install` for artifacts, `runtime
export-disk` for export. There is no transfer command: D6 shares the project live. The help test checks subcommands and
flags.

## Risks / Trade-offs

- [Preparation VMs add cold-start time] → reuse published closures per project
  and lock identity; measure against the accepted 600-second threshold.
- [Provider requalification for Linux exposes locks that never covered it] → the
  refusal names the missing target, and the docs say how to add it per provider.
- [Grants make first use slower] → one grant command accepts the current request
  set for a project and definition, shown before it is accepted.
- [`virtio-fs` is new attack surface and may be slow on many small files] →
  qualify it before the merge gate, grant only the three directories in the
  helper's Seatbelt profile, and measure against the accepted thresholds.
- [The quarantine idea no longer applies] → the guest's reach into the checkout
  equals native's and is documented as such, rather than filtered.

## Migration Plan

Existing VM instances were created with the bundle workload and a private
workspace disk. On the first `up --vm` after this change, such an instance is
refused with a message telling the user to run `devcroft runtime export-disk`
for anything left on that disk, then `up --vm --recreate`. Native instances are
untouched. `add-vm-project-runtime` tasks whose behavior the CLI does not reach
are reopened in the same change that lands this one. Rollback keeps
`DEVCROFT_VM_ROLLBACK`, now documented.

## Open Questions

- Whether libkrun's `virtio-fs` on macOS meets the small-file performance the
  evaluation measured on ext4; if not, which workloads the docs warn about.
- Which providers requalify first for the Linux guest. The order of `nix`,
  `flox`, `devbox`, `devenv`, `mise` and `pixi` determines what the parity test
  can cover first. mise and pixi download artifacts during preparation, so their
  registries enter the preparation egress, and pixi's macOS-only `SDKROOT`
  grants have no Linux counterpart.
- Whether the published crate ships the guest runtime build, or the artifact
  channel from `distribution.md` does.
