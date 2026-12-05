## 0. Measurement gate (record results in `evidence/`, on macOS ARM64 and Linux ARM64)

macOS ARM64 was measured on 2026-12-04, in `evidence/lock-pins-*.json` and `evidence/confined-install-macos-arm64.json`, with the harness in `evidence/harness/`. Linux ARM64 is still open, to be measured through `__materialize` itself (task 1.2), so 0.1–0.3 stay unchecked.

- [ ] 0.1 For each mise backend in the env-provider spec and each pixi dependency kind, record what the lock pins: URL and checksum for every installed artifact (`bytes`), or the version only (`version`). Also record which hosts a locked install contacts beyond the lock's URLs. This fixes the C7 classification and the C3 per-backend host lists.
- [ ] 0.2 Run `mise install --locked` and `pixi install --locked` under a draft materialization policy (staging write only, proxy egress only, empty `HOME`, keychain services denied on macOS). For each backend, record whether it succeeds, which paths and hosts are refused, and whether keychain denial makes the installer fail, hang or skip.
- [ ] 0.3 Measure cold and warm `up` time for one mise and one pixi sample, host-side install against confined install.

## 1. Confined materialization

- [x] 1.1 Add `policy.for_materialization()` with the C2 filesystem grants, the C3 host list and the keychain denial on macOS. Give every rule an origin, and add `materialization:<provider>` and `materialization:<provider>:<backend>` to the origin table in `docs/invariants.md`.
- [x] 1.2 Add the `__materialize` process: a re-exec that applies the plan with `self_restrict`, relays egress to a proxy started for it (with `strict_connect_auth` and `strict_filter` set), and runs the installer with an allowlisted environment. (`src/lifecycle/materialize.rs`; `tests/materialize_confined.rs` passes on macOS ARM64 and Linux ARM64. An environment variable that names a credential, or a URL with userinfo, is refused before anything runs. Unused by a default build until 2.1 and 3.1.)
- [x] 1.3 Inject `[[credentials.broker]]` headers in the materialization proxy for the hosts the lock needs. Log authentication failures as `requested=`. (`materialize::needed_brokers` selects them; the installer gets the placeholder and the route's endpoint. Injection happens on the route only, never in a `CONNECT` tunnel, so routing the installer to it is tasks 2.6 and 3.5.)
- [x] 1.4 Add host-side sealing (C4) in `src/provider/artifacts.rs`: verify, remove write permission, record the digest, and rename atomically under the store lock. Remove a failed staging directory. (`artifacts::seal` publishes by renaming the receipt: the object is built at its final path, since a Conda prefix can't move. `artifacts::remove_object` restores write permission first, and the sweep and both providers use it. Unit tests cover each refusal with a publishing control.)
- [x] 1.5 Reuse `src/lifecycle/attribution.rs` for materialization failures (layer `provider`, exit 3, refused paths and hosts named, pointing to `devcroft logs`). (`attribution::Context` selects the wording; `materialize::failure` returns `ProviderError::Materialization` from this run's output and proxy log. An installer is the package manager, so a store write it is refused is a path, never package-manager authority, and the remedy names no manifest key, since none widens materialization.)
- [x] 1.6 Render the materialization context in `policy --render`, and keep `why`, `doctor` and `status` consistent with it. (`artifacts::seal` writes the applied policy as `materialization.json` before the receipt, and `policy --render` renders that record after the provisioning section, so it shows what the installer ran under; an unreadable record makes the rendering incomplete, exit 1. A test checks every value the backend plan gets appears. `why`, `doctor` and `status` say nothing about materialization yet, so nothing contradicts it; what they must say changes with 2.1, 2.4, 2.5 and 3.1.)

## 2. mise

- [x] 2.1 Switch `src/provider/mise.rs` to confined materialization and bump `ADAPTER` to `mise-confined-1`. Remove the host-side install path. Seal with the policy `materialize::run` applied, and change mise's `resolution_reach` in `policy --render` from host-side to confined. (`materialize::install` runs `mise install --locked`, then `mise env --json` into `env.json`, both confined; the object is sealed with the applied policy. `up` hands the provider a `provider::Materialization` context. mise's TLS needs `com.apple.SecurityServer`, which `nono` denies by default, so the policy re-allows it as a rendered `mach_lookup.allow` rule (C2). `tests/mise_provider_e2e.rs` passes on macOS ARM64 and Linux ARM64, and now checks the record, the rendered host and that nothing is left beside the object.)
- [x] 2.2 Admit every backend and bare registry names resolved by the lock. Keep requiring a lock entry per selected tool, and HTTPS URLs without credentials or fragments. (A tool is a version string or a table with `version`; `http:` keeps its `url`. Each lock entry is checked for its backend, HTTPS `url`/`url_api` and a checksum beside a download. Lock sidecars such as `npm:`'s `aube` are verified against their digest, staged into the object and hashed into its ID. Hosts come from the lock plus each backend's measured hosts, and mise's attestation verifiers stay off, as measured. The installer gets the runtime's `/bin/sh` and `/usr/bin/env`, as a session does. Core `go` and the bare `jq` (aqua) pass end to end on macOS ARM64 and Linux ARM64. Core `node` doesn't install yet: see Risks.)
- [ ] 2.3 Admit `postinstall` and `install_env`. Keep refusing options that disable TLS verification, name a credential or point a path outside the project.
- [ ] 2.4 Classify each tool's pin level from the 0.1 table. Print the single `up` warning for `version` tools, and show `pin:` per tool in `status` and `policy --render`.
- [ ] 2.5 `doctor`: report the environment's or the runtime shell, never the host's `/bin/sh`. Name an unqualified target, and state that `mise run` is unavailable inside.
- [ ] 2.6 Measure which mise settings send a brokered host through the broker's endpoint (`url_replacements`, a backend's API base URL such as GitHub's) with `mise.lock` unchanged and its checksums still verified, and set them for each needed broker. A brokered host with no such setting fails with that named.

## 3. pixi

- [x] 3.1 Switch `src/provider/pixi.rs` to confined materialization and bump `ADAPTER` to `pixi-confined-1`. Remove the host-side install path. Seal with the policy `materialize::run` applied, and change pixi's `resolution_reach` as in 2.1. (`pixi install --locked` runs confined and the prefix is sealed; `pixi shell-hook` runs confined on every `up`. The package cache is inside the object. Measured: pixi needs `/usr/bin/codesign` on macOS and the system CA bundle on Linux, both granted to the installer alone (C2). Attribution no longer blames the policy for a path whose directory the host lacks too. `tests/pixi_provider_e2e.rs` passes on macOS ARM64 and Linux ARM64.)
- [ ] 3.2 Admit PyPI wheels and sdists, editable, path and VCS dependencies, and the project's own editable install. Hash the canonical project root into the object ID when the lock has in-tree dependencies (C5).
- [x] 3.3 Admit Conda post-link scripts and any HTTPS channel. Remove the two-host restriction. Keep refusing disabled TLS verification and URLs with credentials or fragments. (`check_conda_url` admits any HTTPS host without userinfo or a fragment, and `.pixi/config.toml` admits `run-post-link-scripts`; `tls-no-verify` and `mirrors` stay refused, the latter until 3.5 sets it for a broker. Unit tests cover a mirror host reaching the proxy's allowlist.)
- [ ] 3.4 Classify pin levels as in 2.4, and update `doctor`'s scope text.
- [ ] 3.5 Measure whether pixi's `mirrors` (and an auth entry holding the placeholder for the endpoint) send a brokered channel or index through the broker's endpoint with `pixi.lock` unchanged and its hashes still verified, and set them for each needed broker. A brokered host with no such setting fails with that named.

## 4. Targets

- [ ] 4.1 Add CI qualification rows for x64 macOS, x64 glibc Linux and musl Linux. Each row materializes a real mise and pixi project confined, passes a build in the sandbox, and runs the sentinel suite.
- [ ] 4.2 Admit each target in code only after its row passes. Until then, refuse it by name.

## 5. Tests

- [ ] 5.1 Sentinel suite: tools and packages whose executables, post-install steps, post-link scripts and build backends write a marker in the caller's home. After `up`, no marker exists, and the in-prefix writes are present.
- [ ] 5.2 Denial tests: writing another store object, reaching an underived host and reading the caller's home are each refused and named. Each has a permitted control in the same run.
- [ ] 5.3 Credential tests: a keychain credential for a channel host is not presented (macOS). A brokered private channel works, and its value appears nowhere in the object, log or environment.
- [ ] 5.4 End to end: `node = "24"` through core mise, a `cargo:` tool built from source with a declared `rust`, the default pixi pyproject layout with a PyPI dependency, and the existing `http:` and Conda samples, each on macOS and Linux.
- [ ] 5.5 Sealing tests: an escaping symlink, a setuid file and an interrupted install are never published.

## 6. Amend other changes and the docs

- [ ] 6.1 `add-mise-provider`: amend "Locked mise resolution", "Host-side mise sees tools only" and "Host-side materialization executes nothing it downloaded" in its env-provider spec to point to confined materialization, and update its config and cli requirements that state the `http:`-only profile.
- [ ] 6.2 `add-pixi-provider`: amend "Strict Pixi binary materialization" and "Host-side Pixi runs isolated and executes nothing it downloaded" in its env-provider spec, and update its cli support-scope requirement.
- [ ] 6.3 Close `add-mise-aqua-github-backends` as superseded. Its measurement gate is task 0.1, and its `doctor` shell requirement is task 2.5.
- [ ] 6.4 Note in `add-mise-daemons` that real servers (`postgresql`, `redis`) are admitted through this change.
- [ ] 6.5 Update `docs/decisions.md` (the mise and pixi entries, moving them from narrow profiles to confined materialization), `docs/known-gaps.md` (replace both narrow-profile entries with what remains: tasks, `version`-pinned tools and project-keyed objects), `README.md`'s providers table, `openspec/config.yaml`, the mise and pixi samples, and `docs/threat-model.md` if materialization changes what the isolation backs.
- [ ] 6.6 If a crate is added, regenerate `THIRD-PARTY-LICENSES.md`.
