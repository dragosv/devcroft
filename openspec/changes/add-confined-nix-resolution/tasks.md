## 0. Measurement gate (record results in `evidence/`, on macOS ARM64 and Linux ARM64)

- [ ] 0.1 For devenv, nix, flox and devbox, run resolution on a cold and a warm project under a draft resolution policy: daemon socket with `NIX_REMOTE=daemon`, store read-only, empty home, no `/etc/nix`, proxy egress only. Record whether the captured environment is identical to host-side resolution, and every path and host refused. macOS is new; Linux repeats `sandbox-provisioning` P6a under the real policy.
- [ ] 0.2 Record which hosts each provider reaches beyond its lock (devenv's cachix lookups, devbox's cache check), and which `nix.conf` settings nix needs from `NIX_CONFIG`.
- [ ] 0.3 Measure private inputs and substituters: whether an `access-tokens` placeholder or a URL substitution sends a private flake input through the broker's endpoint with the lock's hashes unchanged, and what a caller-configured private substituter loses.
- [ ] 0.4 Check whether flox activation runs scripts shipped in packages (`etc/profile.d`, activation hooks) host-side today.
- [ ] 0.5 Measure cold and warm `up` time for one devenv and one nix sample, host-side against confined.

## 1. The confined process

- [ ] 1.1 Generalize `lifecycle::materialize` to a context, `materialization` or `resolution`, that sets the rules' origin, attribution wording and record location. Add `resolution:<provider>` and `resolution:<provider>:measured` to the origin table in `docs/invariants.md`.
- [ ] 1.2 Add `CompiledPolicy::for_resolution()` with the N2 grants, the daemon socket as its own rendered rule (Seatbelt pathname socket on macOS), and the N3 hosts.
- [ ] 1.3 Add `ProviderError::Resolution` (layer `provider`, exit code 3), with attribution in a `Resolution` context.
- [ ] 1.4 Record the applied policy as `resolution.json` in the state directory, and render it in `policy --render` after provisioning, with the completeness test materialization has.

## 2. Providers

- [ ] 2.1 devenv: run `devenv build shell` and `devenv eval` confined, keeping `resolve_scoped`'s dotfile and runtime directories. Set `ResolutionReach::confined`.
- [ ] 2.2 nix: run `nix flake metadata`, `nix eval` and `nix print-dev-env --json` confined, with the experimental features in `NIX_CONFIG`. Set `ResolutionReach::confined`.
- [ ] 2.3 flox: confine if 0.1 and 0.4 qualify it; otherwise record why in `docs/decisions.md`.
- [ ] 2.4 devbox: confine if 0.1 qualifies it, with `DEVBOX_NO_TELEMETRY` and `DO_NOT_TRACK` set; otherwise record why in `docs/decisions.md`.
- [ ] 2.5 Derive lock hosts from `flake.lock` and `devenv.lock`, and route a private input through a broker where 0.3 found a way. Otherwise fail with the host named.

## 3. Tests

- [ ] 3.1 Denial tests, each with a permitted control in the same run: a `devenv.nix` that reads a file in the caller's home, a flake that fetches an unlocked host, and a write outside the scratch home.
- [ ] 3.2 Equivalence: the captured environment of `samples/devenv-sample` and `samples/nix-flake-sample` matches host-side resolution, apart from `HOME` and `TMPDIR`, on macOS and Linux.
- [ ] 3.3 No fallback: on Linux without mount namespaces, `up` fails closed and runs no provider binary host-side.
- [ ] 3.4 Rendering: `policy --render` shows the resolution context with every grant's origin, and a host-side provider still says so.

## 4. Docs

- [ ] 4.1 Update `docs/invariants.md` ("Two-phase execution"), `docs/known-gaps.md` (the host-side resolution entry), `docs/threat-model.md` (daemon authority and builds) and `docs/decisions.md` (per-provider outcome of the gate).
