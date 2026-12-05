## Why

The mise and pixi providers support one narrow profile each: mise admits only
literal `http:` tools, and pixi admits only binary Conda packages from two
public hosts. Both limits have the same cause, measured in
`add-mise-provider` and `add-pixi-provider` Group 0: their installers run on
the host, and the backends that were refused run code they just downloaded
during installation (mise's core Node, Go and Python backends run the new
runtime; pixi's PyPI path runs the environment's interpreter, and sdists run
their build backend). `docs/decisions.md` records the way to lift that for
both providers: run materialization confined. This change does that, and with
it admits every mise backend and every pixi dependency kind, including
authenticated channels and the remaining host targets.

## What Changes

- **Confined materialization.** `mise install --locked` and
  `pixi install --locked` run in a process restricted before it starts, like
  confined provisioning. It can write only to the object being built,
  which stays unpublished until devcroft seals it. Its egress goes through a proxy that allows only the hosts
  the lock and the backend need. It has an empty `HOME` and no access to the
  caller's credentials, and on macOS that includes the keychain. devcroft seals
  the result into the store on the host side. Installing no longer runs
  anything downloaded outside a boundary.
- **mise: every backend.** `core:*`, `aqua:`, `github:`, `ubi:`, `conda:`,
  `cargo:`, `npm:`, `pipx:`/`pypi:`, `go:`, `gem:`, `spm:`, `asdf:` and
  `vfox:` plugins, and bare registry names. Per-tool options that run code
  (`postinstall`, `install_env`) are admitted, because they now run confined.
- **pixi: every dependency kind.** Conda and PyPI wheels and sdists, editable,
  path and VCS dependencies, the project's own editable install (the default
  `pixi init --format pyproject` layout), and Conda post-link scripts.
- **Any HTTPS channel or index.** An authenticated host takes its credential
  from the existing `[[credentials.broker]]`, injected by the materialization
  proxy. No stored credential of the caller is ever read.
- **Pinning is reported, never assumed.** A tool whose lock pins bytes keeps
  today's artifact guarantee. A tool whose lock pins only a version
  (`npm:`, `cargo:` and others, decided by measurement) is admitted with one
  `up` warning naming it, and `status` shows its pin level.
- **More hosts.** x64 macOS, x64 glibc Linux and musl Linux are admitted once
  each has a real qualification row. Until then they stay refused.
- **Supersedes `add-mise-aqua-github-backends`**, whose measurement gate and
  `doctor` shell fix are carried here.

## Capabilities

### New Capabilities

- `materialization`: confined installation of an artifact provider's
  environment. Covers the restricted process, its filesystem and network
  grants, credential isolation, sealing into the store, and failure
  attribution.

### Modified Capabilities

- `env-provider`: mise admits every backend, and pixi every dependency kind,
  through confined materialization. Hosts, channels and credentials are
  admitted as described above, and the pin level is reported. These replace
  the narrow-profile requirements of `add-mise-provider` and
  `add-pixi-provider`, which this change amends by explicit tasks.
- `config`: mise tool forms and options, and pixi configuration keys, that
  were refused only because the installer ran on the host are now admitted.
- `policy`: `policy --render` shows the materialization context. That covers
  every grant and allowed host, each with an origin, plus the brokered
  credentials it uses.
- `cli`: `doctor`, `status` and `up` report the pin level and the support
  scope without the old profile limits, and `doctor` reports the
  non-host shell.

## Impact

- **Code:** `src/provider/{mise,pixi,artifacts}.rs`, `src/lifecycle/up.rs`,
  the provisioning entry point in `src/bin/devcroft.rs`, `src/proxy/`,
  `src/policy/` (render and origins) and `src/backend_capabilities.rs`.
- **Tests:** `tests/mise_provider_e2e.rs`, `tests/pixi_provider_e2e.rs`, a new
  sentinel suite that asserts nothing runs on the host, and CI rows for each
  new target.
- **Docs:** `docs/decisions.md` (the mise and pixi entries),
  `docs/known-gaps.md`, `docs/invariants.md` (the new origin and the
  materialization context), `README.md` (the providers table),
  `openspec/config.yaml` and the mise and pixi samples.
- **Changes:** `add-mise-provider` and `add-pixi-provider` have requirements
  amended. `add-mise-aqua-github-backends` is closed as superseded.
  `add-mise-daemons` is unblocked for real servers.
- **No new crate** is expected. If one is added, `THIRD-PARTY-LICENSES.md` is
  regenerated.
