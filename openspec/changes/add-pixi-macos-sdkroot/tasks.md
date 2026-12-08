## 1. Config, SDK discovery and policy flag

- [x] 1.1 Parse `[env.pixi] macos_sdk` (`bool` or version string) in `src/config/`, refusing non-macOS use at layer `config` (exit code 2) when enabled.
- [x] 1.2 Add `executable: bool` to read grants in `src/policy/` so `scope_exec_to_read_grants` on macOS omits `(allow process-exec* ...)` for data-only grants (`executable = false`), and display `(no-exec)` with origin `host:macos-sdk` in `policy --render`. (Implemented via `Origin::is_executable()` + `CapabilityPlan.filesystem_read_noexec` + explicit trailing `(deny process-exec* ...)` overriding `nono 0.82.0`'s per-read `process-exec*` allow rule.)
- [x] 1.3 Implement canonical `MacOSX*.sdk` + `SDKSettings.json` discovery, version matching, `SDKROOT`/`CONDA_BUILD_SYSROOT` injection, `SDKSettings.json` staleness fingerprinting and `doctor` reporting in `src/provider/pixi.rs`.

## 2. Verify boundary and native build

- [x] 2.1 Add macOS integration tests in `tests/pixi_provider_e2e.rs` verifying: `policy --render` shows `host:macos-sdk (no-exec)` on `.../SDKs/MacOSX*.sdk` alone, `SDKROOT`/`CONDA_BUILD_SYSROOT` and `SDKROOT/usr/include/stdio.h` readability work inside the sandbox, `/Library/Developer/CommandLineTools/usr/bin/clang` and `/usr/bin/clang` remain denied (`EPERM`), executing a script or Mach-O binary inside a synthetic `MacOSX.sdk` fixture fails `EPERM` under Seatbelt (`seatbelt_noexec_denies_exec_while_allowing_read`), missing requested version fails at layer `provider`, and `base-runtime` provenance records zero `host:` utilities. (An online Conda compiler package install was not added to `pixi-sample` to avoid adding an external network toolchain download to the fixture.)
- [x] 2.2 Document `[env.pixi] macos_sdk` and the data-only `host:macos-sdk` exception in `docs/decisions.md` and `samples/pixi-sample/README.md`, and add `host:macos-sdk` to the origin table in `docs/invariants.md` (`remove-manifest-filesystem` D1).
