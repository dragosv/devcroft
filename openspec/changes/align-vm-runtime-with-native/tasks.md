## 1. Correct the record first

- [x] 1.1 Reopen each `add-vm-project-runtime` task whose cited function the `up --vm` path does not call (2.5, 2.6, 3.1-3.6 as of 2026-11-28), and rewrite the evidence of the rest to cite the CLI path. Review finding 1.
- [x] 1.2 Add the 2026-11-23 hvi stop runs (two `panic-without-stop-intent` failures in nine with the bounded helper, none in eight with the old one) to `results/macos-arm64-hvi-pending-bound.json`, and keep the row's status scoped until they are explained.
- [x] 1.3 Record the workspace-model decision (design D6) and the `network.allow` grant default in `docs/decisions.md`, with the owner's answer. Recorded 2026-11-28: shared `virtio-fs` workspace, HOME and TEMP at host paths; egress needs a grant from the first run; nix first.

## 2. Authority: render equals enforcement

- [x] 2.1 Compile `CompiledVmAuthority` once in `up --vm` and derive the proxy allowlist, broker routes, delivered values and launch record from it. Review finding 2.
- [x] 2.2 Make `policy --render` render that value; delete the grant set `render_vm_policy_plan` builds from requests; test that render, proxy allowlist and launch record are equal.
- [x] 2.3 Extend `RuntimeGrantStore` with egress hosts and forwarded names bound to project identity and definition hash, plus one command that shows and accepts the current request set.
- [x] 2.4 Refuse `[env] forward` and host-referencing `[env.vars]` without a grant; list every host-sourced value delivered at `up`; test with a forwarded secret, granted and not. Review finding 3.

## 3. Host write access

- [x] 3.1 Grant the helper's Seatbelt profile exactly the project root, the sandbox HOME and its scratch directory, and prove from guest root that a fourth host path is unreachable through the share, a symlink or a device, with a positive control. Review finding 4. Done 2026-11-28: helper Seatbelt adds `subpath` read/write for the validated shares only (`experiments/microvm/libkrun/src/sandbox.rs`); `real_libkrun_vm_shared_workspace_home_and_temp_e2e` shows guest root cannot read a host sentinel outside the shares, directly or through a symlink in the project, while files in the shares are readable and writable.
- [ ] 3.2 Describe the guest's reach into the checkout in `docs/threat-model.md` in the same terms as a native sandbox's.

## 4. Environment from the provider

- [ ] 4.1 Make provider capture, shell resolution (`src/shell.rs`) and base-name provenance take a target system, without changing native output (native suite and provenance tests unchanged).
- [x] 4.2 Wire `preparation.rs` into `up --vm`: start a preparation VM, resolve the manifest's provider for `aarch64-linux`, capture the profile. Review finding 5. Done 2026-11-29 for nix: `src/vm/prepare_vm.rs` boots a preparation VM (bundle `prep.img` with the pinned Nix 2.34.9 bootstrap and CA bundle at `/prep`, a clone of the bundle store seed at `/nix` read-write, the project shared, egress through the host proxy to the exploration profile), registers the bootstrap and runs `nix print-dev-env --json` on `devShells.aarch64-linux.default`; the native parser reads it. Measured: 63.5 s for a `mkShellNoCC` with `hello` (`real_libkrun_vm_nix_environment_comes_from_the_project_flake_e2e`, `DEVCROFT_E2E_NETWORK=1`).
- [x] 4.3 Wire `publication.rs`: publish the closure disk under the project namespace and attach it read-only at the native store path. Done 2026-11-29 for nix: the filled store disk is published 0400 per project and recipe (flake fingerprint) with its SHA-256 and captured environment, reused while the flake is unchanged, and mounted read-only at `/nix` in the runtime VM (`dcstore=run`). Open: the helper hashes the 6 GiB store disk at every boot, which dominates later `up` time.
- [ ] 4.4 Refuse by name a lock without `aarch64-linux`, an unqualified provider, and a Darwin provider, at layer `provider`; distinguish "not yet supported in VM mode" from "out of scope".
- [ ] 4.5 Requalify the first provider for the guest (order per design open question) and pass a real `up --vm` for its sample. (2026-11-29: nix is requalified against an inline minimal flake on the pinned nixpkgs lock; `samples/nix-flake-sample` itself has not been brought up in VM mode.)
- [ ] 4.6 Requalify the remaining closure-tier providers (`nix`, `flox`, `devbox`, `devenv`), each with a real `up --vm` of its sample.
- [ ] 4.7 Requalify the artifact-tier providers (`mise`, `pixi`): install for `linux-aarch64` inside preparation, publish the install, keep the `artifact` label, refuse a lock without Linux artifacts by name.
- [ ] 4.8 Resolve the tooling layer (`--tools`, `[tools]`) for the guest and compose it after the project's environment; refuse an unresolvable layer by name.
- [ ] 4.9 Test that every accepted provider either starts in VM mode or is refused by name, with `swift` always refused.

## 5. Shell and userland parity

- [x] 5.1 Build devcroft's multi-call runtime (uutils and brush) for `linux-arm64` into the guest binary, at the host's runtime generation. Done 2026-11-29: `experiments/microvm/guest-runtime` compiles the host's `src/runtime/{names,applets,sh}.rs` (moved `BASE_NAMES` and `GENERATION` to `names.rs`) with the same pinned uutils 0.13.0 and brush versions, static for `aarch64-linux`; `build_keeper_guest.py --runtime` installs it at `/guest-runtime` with `/runtime/<name>` links, and base names the runtime lacks get no busybox link in `/bin`.
- [x] 5.2 Keep the guest image's own base off session `PATH`s and out of resolution candidates. Done 2026-11-29: the guest keeper adopts the prepared environment (`/nix/.devcroft-env.json`) and sets `PATH` to the provider's, then `/runtime`; the image's `/bin` and `/usr/bin` are not on it, and the nix e2e test asserts this. Exception: a bundle-toolchain guest with no prepared environment still puts `/usr/bin` first, until 4.4 retires that path.
- [ ] 5.3 Resolve the guest shell in the native order and use it for SSH login, `shell` fallback and service commands. Partial 2026-11-29: the guest keeper picks the first `sh` on the provider `PATH` inside `/nix/store`, else the runtime's, and sets `SHELL` and `DEVCROFT_SHELL` (which the SSH server reads); `up --vm` records it and `devcroft shell` starts it (nix e2e: bash from the flake's closure). Open: the closure-requisites tier of `src/shell.rs`, and VM service commands (VM mode has no `[services]` yet).
- [x] 5.4 Report the per-name provenance record for VM instances at `up` and `status`. Done 2026-11-29: `up --vm` probes every base name by `PATH` (never a builtin) and by absolute path in the ready guest, classifies each as `closure:`, `runtime:gen-N:`, `image:` or `absent`, stores it in the instance metadata, and prints the shell and a per-kind summary at `up` and `status` (nix e2e: 47 closure, 1 runtime).
- [x] 5.5 Add a parity test: the same sample natively and in a VM, every base name in both lookup forms run in a real guest, provenance kinds compared. Done 2026-12-03: `real_libkrun_vm_base_runtime_matches_native_for_the_same_project_e2e` brings one nix flake project (`mkShellNoCC` with `hello`, devShells for `aarch64-darwin` and `aarch64-linux` on the pinned nixpkgs) up natively and then in a VM, parses both `base.runtime` sections of `policy --render`, and requires the same kind for every base name in both lookup forms (measured: closure 139, runtime 3 on each side); then it runs every entry of the VM record in the guest and checks that it is the file recorded. To make the absolute paths agree, the guest keeper now applies rule B itself (`/bin/<name>` and `/usr/bin/<name>` link to the bare name's target, from `src/runtime/targets.rs`, shared with native `namespace::compute`), and VM `policy --render` prints the guest record. The project is a test fixture, not `samples/nix-flake-sample` (task 4.5).

## 6. Workspace, HOME and TEMP

- [x] 6.1 Build the helper with libkrun's `virtio-fs` device and add three shares to the launch record: project root, sandbox HOME, sandbox scratch directory, each with its host path as guest mount point. Review finding 7. Done 2026-11-28: launch record `shares` (`HelperShare`, validated in the helper's `config.rs`), one `FsDevice` per share, kernel `artifacts/kernel-virtiofs` (`CONFIG_FUSE_FS`, `CONFIG_VIRTIO_FS`).
- [x] 6.2 Mount the shares in guest init at their host paths, and set `HOME`, `TMPDIR`, `TMP` and `TEMP` for sessions as native does. Done 2026-11-28: `guest/init.c` mounts `dcshare=` shares at their host paths (`nosuid,nodev`) and gives the keeper `HOME`, `TMPDIR`, `TMP`, `TEMP`; the guest keeper grants every virtio-fs mount read/write before restricting itself.
- [x] 6.3 Start `exec`, `shell` and `ssh` in the host working directory's path. Review finding 9. Done 2026-11-28: `map_guest_cwd` returns the host working directory when it is inside a share, else the project root; unit test and the shares e2e test.
- [x] 6.4 Qualify the share on macOS ARM64: small-file build time against the accepted thresholds, case-insensitivity, uid/mode mapping, symlinks out of a share, change notification, helper and guest crash during writes; record the result and list differences in `docs/known-gaps.md`. Done 2026-11-29: `experiments/microvm/share_probe.py`, result `results/macos-arm64-virtiofs-share-qualification.json`; differences in `docs/known-gaps.md` ("VM mode (opt-in): shared directories…"). Small files ~89x slower than guest tmpfs, a real build 1.19x; case-insensitive as on macOS; host changes not reported to guest inotify; synced and unsynced writes reached the host after helper SIGKILL. The `LinuxSimplifiedFixedOwner` attribute-cache defect led to `LinuxSimplified`. No measured threshold covers build time; none was breached.
- [x] 6.5 Remove `runtime sync-in`, `runtime sync-out` and `up --sync`, and the private workspace disk. Review findings 7 and 8. Done 2026-11-29: `runtime sync-in`, `runtime sync-out`, `up --sync` and the ustar transfer code are gone; `up --vm` attaches no private workspace disk (`data_seed` is accepted and ignored); guest init mounts `/dev/vdd` only when present and unmounts the shares on shutdown.
- [x] 6.6 Make `rm` on a VM instance remove the sandbox HOME and VM state as native `rm` does, never the project's files, with `--yes` required off a terminal. Done 2026-11-29: VM `down` empties the scratch directory and VM `rm` removes it and `.devcroft/<name>` (HOME) as native does; the shares e2e test checks the project files survive.
- [x] 6.7 Refuse restarting an instance created with a private workspace disk, pointing at `runtime export-disk` and `up --vm --recreate`. Done 2026-11-29: `up --vm` on an instance with no recorded shares refuses, naming `runtime export-disk` and `up --vm --recreate`; covered in `vm_ssh_config_gates_on_trusted_editor_grant_and_preserves_native_default`.

## 7. Structure

- [ ] 7.1 Add one instance resolver returning native or VM, and replace per-command `load_vm_instance` branching in `src/bin/devcroft.rs`. Review finding 6.
- [ ] 7.2 Split `src/vm/cli_runtime.rs` into lifecycle, authority, workspace and rendering modules.

## 8. CLI surface and docs

- [ ] 8.1 Settle the spelling (`--runtime <process|vm>`, `--vm` alias) and regroup `runtime` subcommands by purpose. Review finding 11.
- [ ] 8.2 List every VM command and flag in `USAGE` and command usage lines; extend `tests/cli_help_and_version.rs` to subcommands and flags. Review finding 10.
- [ ] 8.3 Make missing-bundle and unqualified-host errors name the next command; add VM checks to `doctor`.
- [ ] 8.4 Show provider, lock identity, shell provenance and workspace state in `status` for VM instances. Review finding 12.
- [ ] 8.5 Describe VM mode, its differences from native and `DEVCROFT_VM_ROLLBACK` in README, `docs/known-gaps.md`, `docs/threat-model.md`, `docs/base-runtime.md` and `AGENTS.md`. Review finding 12.

## 9. Merge gate

- [ ] 9.1 Run the native suite, the VM parity test and the VM e2e tests on macOS ARM64 with no skips, and record the run.
- [ ] 9.2 Confirm every review finding is fixed or recorded as a decided limit in `docs/decisions.md` before merging `microvm` into `dev`.
- [ ] 9.3 Decide how `devcroft trust` (`add-manifest-approval`) and `runtime grant` relate in VM mode. Found when rebasing onto `dev` on 2026-12-31: `runtime grant` covers `network.allow` and `[env] forward` for one manifest revision, but `up --vm` never consults the approval record, so it delivers the user's `[credentials] env` and brokers to a checkout that is not approved. Native withholds both (`add-manifest-approval` D7). Also decide whether the shared project directory must hide `devcroft.toml` and protect `.git`, as native does.
- [ ] 9.4 Rebuild the guest images at runtime generation 5 and rerun the parity test (5.5). `guest-runtime` compiles and links for `aarch64-linux` at generation 5 with the host lockfile's versions, but no VM has booted it. With rustc 1.100.1 and Zig 0.17.1, `zig-linker.sh` fails on `--fix-cortex-a53-843419`, which rustc passes and Zig rejects; decide how the script handles it.
