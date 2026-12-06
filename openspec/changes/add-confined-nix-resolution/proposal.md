## Why

For the Nix-based providers, resolution still runs host-side as the caller,
before any boundary exists. devenv and nix evaluate the repository's own Nix
(`devenv.nix`, `flake.nix`), and flox activates the environment. That
evaluation can read anything the caller can, including `~/.ssh`, reach any
host with the caller's stored credentials (`nix.conf` `access-tokens`,
netrc), and write the caller's home. `docs/known-gaps.md` and
`policy --render` say so ("resolution: host-side … not confined").
`add-confined-materialization` removed the same gap for mise and pixi with a
process that restricts itself before running the installer. This change runs
Nix resolution in the same kind of process.

The builds themselves are already outside the caller's account: the Nix
daemon runs them as its build users, in Nix's build sandbox on Linux.
`sandbox-provisioning` P6 measured that resolution can't run without the
daemon. So the evaluator keeps the daemon socket and loses the rest.

## What Changes

- **Confined resolution for devenv and nix**, in that order of value. The
  evaluator runs in a restricted process with:
  - the Nix daemon socket, and `NIX_REMOTE=daemon` so it never opens a
    local store;
  - the store read-only;
  - an empty, scoped home and `TMPDIR`, and none of the caller's
    credentials;
  - egress only through a proxy of its own, to the hosts the project's lock
    names (`flake.lock`, `devenv.lock`) and each provider's measured hosts.
- **flox and devbox are decided by measurement.** flox's activation and
  devbox's `shellenv --pure` read the environment as data, but Group 0
  checks whether either runs package code. A provider is confined only if
  its resolution works confined. Otherwise it stays host-side, as
  `policy --render` already says.
- **Private inputs and substituters** use `[[credentials.broker]]` where Nix
  can be pointed at the broker's endpoint. Otherwise they fail with the host
  named. The caller's stored tokens are never read.
- **Inspectable and attributed.** `policy --render` shows a resolution
  context with every grant and host and its origin. A failure names what the
  policy refused, at layer `provider`, exit code 3.
- **No fallback.** A provider whose resolution is confined never falls back
  to host-side resolution. A host that can't confine it fails closed.

## Capabilities

### New Capabilities

- `nix-resolution`: confined resolution for the Nix-based providers. Covers
  the restricted process, its filesystem, daemon and network grants,
  credential isolation, the per-provider rollout and failure attribution.

### Modified Capabilities

- `policy`: `policy --render` shows the resolution context of a provider
  whose resolution is confined.
- `env-provider`: devenv and nix resolve confined. flox and devbox resolve
  confined if the measurement gate qualifies them.

## Impact

- **Code:**
  - `src/lifecycle/materialize.rs`: the confined process, generalized to a
    resolution context;
  - `src/provider/{devenv,nix,flox,devbox}.rs`: resolution;
  - `src/policy/` and `src/bin/devcroft.rs`: the context, `policy --render`
    and the provisioning reach message.
- **Origins:** adds `resolution:<provider>` to the origin table in
  `docs/invariants.md`.
- **Docs:** `docs/invariants.md` ("Two-phase execution"),
  `docs/known-gaps.md` (the host-side resolution entry),
  `docs/threat-model.md` and `docs/decisions.md`.
- **Unchanged:**
  - the daemon's authority and where builds run;
  - the closure-tier guarantee;
  - sessions.
- **Dependencies:** none new.
