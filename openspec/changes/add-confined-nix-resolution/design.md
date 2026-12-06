## Context

devcroft's provisioning has two halves (`docs/invariants.md`, "Two-phase
execution"):
- **Project code is confined.** devcroft's hooks and the provider's
  activation script run in the provisioning process, under the provisioning
  policy.
- **Resolution is trusted.** It runs host-side at `up`, as the caller, before
  any boundary exists.

For the Nix-based providers, resolution is:

| Provider | Command | Evaluates |
|---|---|---|
| nix | `nix flake metadata`, `nix eval`, `nix print-dev-env --json` | `flake.nix`, the repository's Nix |
| devenv | `devenv build shell`, `devenv eval` | `devenv.nix`, the repository's Nix |
| flox | `flox activate -- env -0` on a hook-free copy | the manifest and lock, as data |
| devbox | `devbox shellenv --pure` | `devbox.json` and `devbox.lock`, as data |

`sandbox-provisioning` P6 and P6a (archived design, measured on Linux)
established what that half needs:
- **The daemon.** Resolution can't run without the Nix daemon.
- **No real home.** None of the three measured providers needs the caller's
  home: an empty writable one gave byte-identical output.
- **Daemon mode must be forced.** A view must present `/nix` read-only or
  pin `NIX_REMOTE=daemon`, or nix opens a local store.
- **nix reads `/etc/nix`** for its experimental features.
- **devbox always goes to the network** on a project it hasn't resolved, and
  spawns telemetry.
- **devenv needs** only the store, the socket, `/etc/ssl`,
  `/etc/resolv.conf` and a home.

`add-confined-materialization` built `__materialize` for mise and pixi:
- a re-exec of devcroft that applies a capability plan with `self_restrict`;
- relays egress to a proxy started for it;
- runs the provider binary with an environment devcroft builds;
- reports failures through `lifecycle::attribution`, and records its policy
  for `policy --render`.

This change reuses that process for Nix resolution.

## Goals / Non-Goals

**Goals:**

- Repository Nix evaluated at `up` can't read the caller's home, present the
  caller's credentials, write outside its scratch, or reach hosts its lock
  doesn't name.
- The environment captured is unchanged, so sessions behave as before.
- Every grant is rendered with an origin, and every failure is attributed.

**Non-Goals:**

- **Confining the daemon or the builds.** The daemon runs builds as its
  build users. On Linux they run inside Nix's build sandbox. On macOS that
  sandbox is off by default, and this change doesn't alter it.
  `docs/threat-model.md` keeps stating it.
- **Taking the daemon away from resolution.** P6 measured that resolution
  doesn't work without it.
- **A stronger isolation tier.** This is accident protection on a shared
  kernel, like every other boundary devcroft has.
- **Changing sessions, the closure tier, or which providers are supported.**

## Decisions

### N1. One confined process, two contexts

`lifecycle::materialize` becomes the confined-provider process for both
installation and resolution. A request names its context, `materialization`
or `resolution`. That decides:
- the origin its rules carry (`materialization:<provider>` or
  `resolution:<provider>`);
- the wording of attribution;
- where its record is kept.

Two near-identical processes would drift; the boundary code
(listener-before-restriction, relay, mount view, credential refusal) is the
same.

*Alternative considered:* running resolution inside the provisioning process.
Rejected for the reason `add-confined-materialization` C1 gives: the
activation script would then hold the daemon socket, which P2b forbids for
project code.

### N2. Filesystem and daemon

- **Read:**
  - `/nix/store`;
  - the provider's binary and its runtime closure (origin `provider:<name>`);
  - the project directory;
  - `/etc/ssl` through the trust store (origin `trust-store`);
  - `/etc/resolv.conf` where the view needs it.
- **Write:**
  - the sandbox's resolution home and `TMPDIR`, under its state or artifact
    directory;
  - devenv's dotfile and runtime directories, which devcroft already moves
    into the sandbox's artifact directory (`resolve_scoped`).
- **Daemon:** the socket, connect only, with `NIX_REMOTE=daemon`. `/nix/var`
  otherwise isn't shown, and `/nix` is never writable.
- **Not granted:** the caller's home, which the baseline denials keep out
  anyway, `/etc/nix`, `/usr/bin` and the host's `PATH`.

nix's experimental features come from `NIX_CONFIG`, set by devcroft, instead
of `/etc/nix/nix.conf`. That file can hold `access-tokens`, and substituter
settings belong to the daemon. Group 0 records whether anything else in
`/etc/nix` is needed.

On macOS the socket is a pathname Unix socket, which Seatbelt denies under
network deny unless it is granted (`add-macos-unix-socket-scoping`). It's
granted by path, with its own rendered rule.

### N3. Network

The proxy allows:
1. hosts named by the lock's inputs (`flake.lock` `original`/`locked` URLs,
   `devenv.lock` the same), with origin `resolution:<provider>`. An input
   already in the store isn't fetched, so a warm project makes no connection.
2. each provider's measured hosts, with origin
   `resolution:<provider>:measured`, from Group 0. devenv's cachix lookups
   and devbox's `cache.nixos.org` check are expected there. Telemetry isn't
   allowed. devcroft sets `DEVBOX_NO_TELEMETRY` and `DO_NOT_TRACK`.

Nothing else is reachable. Substitution and builds go through the daemon,
which isn't behind this proxy; that's stated, not hidden.

### N4. Credentials

The evaluator gets an empty home, an environment devcroft builds, and no
`nix.conf` of the caller's, so `access-tokens` and netrc never reach it. A
private input is served by `[[credentials.broker]]` only where nix can be
pointed at the broker's endpoint without changing the lock's hashes:
- an `access-tokens` entry holding the placeholder;
- a URL substitution for the input's host.

Group 0 measures which of these works. Until one does, a private input that
isn't in the store fails with its host named. It's never served by reading
the caller's tokens.

### N5. Rollout by measurement

devenv and nix are confined once Group 0 shows their resolution captures an
identical environment confined, on macOS ARM64 and Linux ARM64. flox and
devbox are measured the same way. flox is also checked for whether
activation runs package-provided scripts. If it does, confining it is worth
more than the "data only" ranking suggests. A provider that doesn't qualify
keeps host-side resolution, and the rendering keeps saying so.
`ResolutionReach::confined` already carries that per provider.

### N6. Records and rendering

There is no store object to seal, so the applied policy is recorded in the
sandbox's state directory, `resolution.json`, at each `up`. `policy --render`
shows it as the resolution context after provisioning, with the same
completeness test as materialization: every value of the capability plan
appears with its origin.

### N7. Errors

A confined resolution failure is `ProviderError::Materialization`'s sibling,
`ProviderError::Resolution`: layer `provider`, exit code 3. Its message comes
from `attribution::explain` in a `Resolution` context. The provider-specific
failures stay as they are (no devShell, missing lock, unusable Nix).

## Risks / Trade-offs

- **[Risk] Daemon authority remains.** A confined evaluator can still have
  the daemon build any derivation, including one that reads what the build
  user can read. → This is stated in `policy --render` and the threat model.
  Builds stay in the daemon's sandbox where Nix provides one.
- **[Risk] Private substituters configured in the caller's `nix.conf` stop
  working for the evaluator.** Substituters the daemon trusts keep working,
  because the daemon fetches. → Group 0 measures what breaks. The fix is
  daemon-side configuration or a broker, never reading the caller's file.
- **[Risk] Cold resolution gets slower** by one confined process and a proxy.
  → Measured in Group 0 against host-side.
- **[Risk] devbox may need the network on every cold run.** → If its hosts
  can't be derived, devbox stays host-side (N5).
- **[Trade-off] `/etc/nix` isn't granted.** A host that relies on it for
  client-side settings other than experimental features may resolve
  differently. → Group 0 records the settings it needs, and devcroft passes
  them in `NIX_CONFIG`.

## Migration Plan

No manifest or state migration. The first `up` after upgrading resolves
confined and records `resolution.json`. A provider's staleness fingerprint
doesn't change, so existing sandboxes aren't marked stale by the upgrade
alone.

## Open Questions

- Can a private flake input be brokered without TLS interception (N4)?
- Does flox activation run package scripts host-side (N5)?
- Does devenv's evaluation need any host path beyond P6a's list on macOS?
