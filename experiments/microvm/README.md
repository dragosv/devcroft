# microVM experiments

This is the experimental implementation of `evaluate-microvm-runtimes`.
`libkrun/` and `hvi/` have their own Cargo workspaces and lockfiles. The main devcroft build and
published crate do not depend on it. No production VM dispatch exists yet.

The [native assessment](results/macos-arm64-evaluation-assessment-v16.json) records
the owner's Task 4.5 conditional opt-in decision for `libkrun` on `macos-arm64`
(unlocking `add-vm-project-runtime`, with the process tier still default), built
on the `v15` native evidence across both adapters (180-case hardened density
comparison, clean reconstruction, final SSH fault recovery, host vsock fuzzing/hardening,
and real CLI/TLS regressions against the five backend criteria). General production
and default adoption, unmeasured Linux/x86-64 platforms, hostile preparation
confinement, production lifecycle/resource/credential handling, and physical host
suspend remain blocked until their open gates close.

## hvi macOS ARM64 comparison

The isolated `hvi/` workspace now passes eight functional rows with the same
kernel, initramfs and disk images already used by libkrun: Stage A, keeper/SSH,
Alpine build/Redis, private adaptable base, Alpine editor, and Nix SSH, workload
and editor. The final reviewed patch run covers 25 clean/crash-recovery boots.
See [hvi confinement and validation](fixtures/hvi-macos-confinement.json) and
`results/hvi-macos-arm64-*.json` for actual events, hashes and raw log paths.

`python3 experiments/microvm/build_hvi.py` prepares the fixed upstream revision,
verifies the exact local patch/effective source diff, builds the separately
locked helper and signs it on macOS. Run any common `*_smoke.py` harness with
`--helper experiments/microvm/hvi/target/debug/devcroft-hvi-spike`. No production
build depends on hvi. The helper uses hvi's native process-wide deny-default
Seatbelt after resource acquisition and before I/O/vCPU threads, with no host
filesystem shares or NIC. Actual retained disk descriptors are checked for
RO/RW modes and unexpected regular files are rejected. Negative probes run on
the first vcpu0 safepoint before its first guest entry; source ordering covers
the other vCPU threads. Preopened descriptors remain usable after confinement.

The pinned hvi API exposes only one fixed guest agent port. The recorded
[local patch](patches/hvi-vsock-fixed-ports.patch) adds preopened Unix listeners
for host-selected guest ports. This helper configures only control 1024,
keeper 1025 and SSH 1026. Each connection validates the guest source port before
handshake, credit, data or teardown, and all outgoing control/data packets retain
the selected port. The extension changes no Seatbelt grants and uses no extra
sidecar or guest multiplexer. Native vsock tests include cross-port injection.

The earlier SSH calibration failed its console-capture gate because hvi writes
guest console output to stdout while libkrun uses stderr. The common harness now
checks both bounded streams, records the stream, and attributes the adapter from
actual pinned helper provenance. The failure and passing reruns remain recorded.
An initial double-lock integration failure was also retained in the raw runs;
the wrapper now leaves disk locking to hvi's own shared-RO/exclusive-RW locks.

hvi's `File::sync_data` flush uses `F_FULLFSYNC` in the recorded Rust 1.95 macOS
implementation; this is source-level alignment, not a power-loss test or matched
performance result. The pinned API exposes no RNG or balloon device, so memory
recovery parity remains open. Native Linux/x86-64, trusted Remote-SSH, actual agent
completion, fault coverage and density remain separate unqualified rows.

[Brig reference](fixtures/brig-reference.json) records the owner-requested design
comparison. Its 4 GiB agent allocations and 1.5x relative regression gate do not
provide our absolute E5 limits. The owner subsequently accepted the devcroft
limits in [the frozen E5 record](fixtures/no-go-thresholds.json) before density
collection: 4096 MiB after build/60 s idle, 600 s cold preparation with downloaded
inputs, 5 s session start in a prepared VM, and 8 GiB physical storage per environment.

## Linux ARM64 nested diagnostics

`libkrun/src/linux.rs` installs a fail-closed host boundary while `/proc/self/task`
contains exactly one thread, before payload/device constructors and `build()`.
It requires Landlock ABI 6 or newer, grants immutable inputs read-only and only
the owned instance/device paths needed for boot, and handles TCP/IPC scopes.
The compiled rust-vmm `seccompiler` policy has 41 syscall names selected from
post-filter traces of successful Stage A, keeper and real workload runs. Every
miss kills the process. Socket family, destination-less sends, thread-only clone
flags and the thread-name `prctl` are constrained. Host `connect`, addressed sends,
exec, fork-like clone, ptrace and io_uring are unavailable. There is no log/bypass
mode. The helper refuses unsupported architectures rather than inventing a list.

Seven separate fixed probes die with SIGSYS; filesystem read/write denials and
working input/private-file/Unix/thread controls pass. The probes fork only in the
single-threaded **selftest before restriction**, reuse already-hashed inputs,
close ambient descriptors and apply the real policy in each child. VMM runs never
fork after restriction. Stage A additionally reads every helper thread's status
from the controller at READY and requires seccomp mode 2 plus `NoNewPrivs=1`.

[Measured inventory](fixtures/libkrun-linux-aarch64-syscalls.json) includes archive
hashes, filtered roots/threads and the final-policy reruns. The labelled
`results/libkrun-linux-arm64-nested-*.json` records common-artifact Stage A,
Alpine and Nix builds/Redis/restart/SIGKILL. The outer machine is this M4 Mac,
Lima/VZ 4 vCPUs/4 GiB, with nested KVM API 12 and Linux Landlock ABI 7. This does
**not** qualify a native Linux host or x86-64, and traced timings are not used for
the native comparison. The [matrix](fixtures/hardware-matrix.json) names missing
hardware rows explicitly.

Build with `python3 experiments/microvm/build_linux_helper.py`; the static Linux
ARM64 target uses the recorded Zig linker and its own lockfile. The dedicated
mount-free Lima instance uses [nested-builder.yaml](kernel/nested-builder.yaml).
`nested_probe.py <row> --out <path> --trace` copies inputs and keeps full raw logs;
it stops the builder in `finally` unless `--keep-running` is explicitly selected.
An exclusive controller lock prevents concurrent uploads from truncating shared
inputs. Tests retain calibration failures: missing Linux `/private/tmp`, BusyBox
netcat without Unix `-U`, and redundant large-image hashing under strace. The
final runner uses `/tmp`, OpenBSD netcat and prevalidated single-threaded probe children.

The common control-frame reader now bounds the whole frame deadline, preserves
pipelined frames and peeks chunks rather than issuing one syscall per byte.
Four framing tests, the 26-test host suite and two-boot native macOS regressions
for both adapters pass. Guest policy, kernel and runtime images remain unchanged.

## Current result

The pinned libkrun **2.0**, plus the recorded local half-close patch, boots a
Linux ARM64 Stage-A guest on macOS with
Seatbelt applied **before** payload loading, devices or `VmmBuilder::build()`.
Only raw block devices, console, plain vsock, RNG and balloon are configured.
There is no NIC, TSI, virtiofs share or host project execution.

The latest two-boot run **passed** READY, ping, half-close with 130,816 bytes of
pending input and matching responses, oversized-frame rejection, backend
read-only enforcement, private raw state persistence and normal shutdown.
Its seven Seatbelt checks passed. The newly built kernel exposes Landlock ABI 6;
a guest child process demonstrated allowed read/write and denied read/write
outside its path grant. See [current evidence](results/libkrun-macos-arm64-landlock.json).
That earlier run used direct Landlock syscalls.

The [keeper integration run](results/libkrun-macos-arm64-keeper.json) adds the
actual `src/keeper` implementation, cross-compiled with nono **0.77.0**, and a
hash-pinned Alpine static BusyBox. Both cold boots passed separate stdout/stderr,
exit status, 128 KiB binary stdin with EOF, request environment/cwd, PTY and resize,
INT/TERM/HUP, session-query/disconnect cleanup and malformed/oversized keeper
frames. Commands launched by the keeper demonstrated allowed workspace writes,
denied private-file reads, denied runtime-data writes and denied TCP bind, with
working controls before restriction. `nono` applies before the first keeper/relay
thread and is inherited by its sessions. The kernel now includes Unix98 PTYs.

The fixed host channels are `control.sock` → vsock 1024 (PID 1 administration)
and `keeper.sock` → vsock 1025 (keeper framing, relayed to its guest Unix socket),
plus `ssh.sock` → vsock 1026 for SSH/SFTP. All remain inside the private instance directory and exact Seatbelt socket
grants. The default console now creates a real hvc0 terminal; guest logs flow
through the helper's bounded stderr capture. libkrun logs repeated ENOTCONN
shutdown warnings at connection teardown; functional checks pass, but that noise
remains recorded in the raw evidence.

The [SSH/SFTP run](results/libkrun-macos-arm64-ssh.json) reuses the actual
`src/ssh/server.rs` and `src/ssh/sftp.rs`, with russh 0.62.5 and russh-sftp 2.4.0.
Two VMs run simultaneously. Real system OpenSSH clients exercise exec, separated
stdout/stderr, nonzero exit, 128 KiB binary stdin/EOF, an interactive shell, PTY
resize via local SIGWINCH and Ctrl-C. SFTP uploads, renames, downloads and removes
128 KiB, while nono rejects private-file reads and runtime-data writes. SSH
commands also cannot read the private raw bootstrap disk. Both VMs forward their
own HTTP identity fixture on `127.0.0.1:8080`; a live destination on 8081 is
denied. Wrong and sibling client keys fail authentication, and pinned host keys
refuse a sibling endpoint. One VM cold-restarts with its private host key while
the sibling remains available. Owned helpers are reaped and their endpoints
removed after the run. The shared runtime disk remains unchanged.

Real clients exposed an existing SSH authentication bug: comparing `PublicKey`
also compared the local file comment, which the wire identity omits. The server
now compares cryptographic key data; a regression test covers commented keys
without changing rejection of other keys.

The [real workload run](results/libkrun-macos-arm64-workload.json) adds an
immutable Alpine GCC/make/Redis filesystem and a separate private ext4 workspace.
Both VMs compile upstream xxHash 0.8.3, run its `test_sanity`, verify 2,048 small
files against SHA-256 inputs, hash those files with the compiled executable and
export the ARM64 ELF. Both run real Redis 8.4.2 on guest port 6379, with AOF and
`appendfsync always`, also exercised over SSH forwarding.

One VM clean-restarts, then its helper receives SIGKILL during a progressing
Redis SET workload. After both restarts, the previously built binaries and
small-file checksums match without rebuilding; all 32 separately acknowledged
durable keys match. The sibling Redis keeps its run ID and data. The crash boot
logs ext4 journal recovery. The toolchain image remains byte-identical and owned
helpers/endpoints are cleaned up. This tests helper termination while the host
stays running, not host power loss or every storage fault.

Redis exposed missing madvise syscalls and procfs page monitoring in the minimal
kernel. It now enables `ADVISE_SYSCALLS` and `PROC_PAGE_MONITOR`; the workload
policy grants read access to the VM's own procfs, never the host's. Redis's ARM64
copy-on-write safety check explicitly passes without an `ignore-warnings`
bypass. Other system checks retain a slow-clocksource warning/skips. Performance
is not qualified.

The [guest-served editor run](results/libkrun-macos-arm64-editor.json) passes with
code-server 4.145.2 and real headless Chrome in a fresh profile, reached only
through a pinned-key SSH tunnel over vsock. The browser logs in, opens `main.c`
from Explorer, saves new C source, explicitly trusts this disposable fixture
when the terminal requests it, then compiles and runs the program through the
actual xterm UI. The probe uses an xterm paste event without the system clipboard.
Independent SSH reads verify exact source, output and an exported AArch64 ELF.
After a clean cold restart, those files match before reopening the browser;
the second browser sees the persisted source and the binary hash is unchanged.
Both boots pass bidirectional WebSocket activity, shutdown and endpoint cleanup;
the read-only editor image hash is unchanged. Screenshots and raw logs are linked
from the result. This is the Alpine/npm row with 2 vCPUs and 1 GiB, not the Nix
closure or the separately labelled trusted Remote-SSH row.

The browser retains duplicate TypeScript extension registration, missing-asset
and blocked-gallery errors. Installing extensions or using an agent/API is not
qualified. Calibration failures are retained, including an empty runtime APK
closure caught by a real boot and a UI probe that initially selected Chat's
Monaco instead of the file editor. The final probe checks the file editor and
terminal focus, then gates success on independently verified guest files.

The separately declared Nix closure now passes the same functional rows on
libkrun/macOS ARM64. Its locked flake contains GCC 15.3.0, Redis 8.8.1 and
code-server 4.115.0. All 146 NARs were verified and materialized in an empty
store without network before exporting the read-only runtime filesystem:

- [Nix workload/crash evidence](results/libkrun-macos-arm64-nix-workload.json):
  two real guest builds, upstream sanity tests, 2,048 small files, two Redis
  services on port 6379, clean restart and helper SIGKILL during 28,920 observed
  SET calls. All 32 acknowledged keys and existing build outputs recover; the
  sibling keeps its run ID/data. Exported AArch64 executables name the native
  `/nix/store` glibc loader.
- [Nix editor evidence](results/libkrun-macos-arm64-nix-editor.json): real Chrome
  edit/save, compile/run through the integrated terminal, independently checked
  source/output/Nix-linked ELF, and cold-restart persistence before reopening.
  This uses the Nix-packaged editor, not the Alpine/npm image.
- [Nix SSH/keeper evidence](results/libkrun-macos-arm64-nix-ssh.json): two VMs,
  OpenSSH/SFTP/interactive PTY/resize/Ctrl-C, real keeper protocol/signal probes,
  allowed/denied access, forwarding, cross-instance key refusal and restart.

All three runs leave the immutable image unchanged, reap their owned helpers
and remove endpoints. They retain application diagnostics, including missing
assets, generic browser errors and inability to retrieve a MAC address from the
NIC-less guest. The bootstrap's first attempt failed because BusyBox `cp` lacks
the official installer's `--preserve` option; GNU coreutils was added to the
builder only. Raw calibration and successful build logs remain under `runs/`.
Versions and image sizes differ deliberately from the earlier Alpine fixtures;
these are not matched performance comparisons. The Nix source pin reuses only
xxHash and small-file inputs from `workload-source.json`; that file's service
description applies to Alpine, while this row's Redis comes from the flake.

The [adaptable-base run](results/libkrun-macos-arm64-adaptable.json) adds a private
writable rootfs and a bounded administrative setup phase. Five clean boots across
three instances demonstrate the actual transition: GCC works on the baseline,
the zlib program fails for missing `zlib.h`, fixed offline APKs install through
PID 1, then the real keeper compiles and runs a zlib compression round trip.
After cold restart the existing executable runs without rebuilding. A new
instance starts from the empty seed and reconstructs the same header, library,
source and executable SHA-256 hashes from the recipe, without copying the first
instance's modified disk. A third fresh baseline fails the missing-dependency
build when setup is omitted. Empty install inputs, missing hashes, foreign URLs,
path escapes, corrupt APKs and symlink inputs fail host recipe validation.

This still uses four disks. The private ext4 disk contains disjoint `rootfs`
and `workspace` subtrees; only the latter is bind-mounted at `/workspace` and
granted read-write access. Guest nono grants read-only access to the rootfs.
Normal sessions cannot append to the installed header or remove the package,
although the filesystem itself remains writable for administrative setup.
The immutable input image remains unchanged. All owned helpers and endpoints
are cleaned up. A mismatched seed is rejected before instance/key/helper creation.

The setup guest withholds keeper/SSH until `SETUP CLOSE`. Its control parser on
the existing private `control.sock` accepts only the compiled-in recipe hash
and fixed apply/close operations; no paths, packages or shell strings come from
the wire. APK input hashes/signatures are checked, install uses `--no-network`
and `--no-scripts`, and there is no guest NIC/TSI. Wrong hashes, path injection,
oversized frames, duplicate application and reopening after close are refused.
The window cannot reopen within that boot. Administrative child processes and
baseline copying have deadlines; control descriptors have close-on-exec.
The exact recipe and separate runtime/setup initramfs identities are retained.

This is one trusted fixture recipe using Alpine APK, not the production package
mechanism or a general privileged shell/API. Setup interruption/recovery, other
adapters/platforms and full fleet/security qualification remain open. Omitting
the whole setup is the runtime negative control; empty/floating recipe inputs
are separately rejected before guest creation.

This does not qualify a complete backend. The original keeper/SSH fixture has
an in-memory workspace; the workload fixture uses ext4. Both are Alpine-based
fixtures; the Nix closure is a separate image/guest row. Complete project policy,
the separately labelled trusted Remote-SSH path,
production credential delivery, remaining failure modes and density tests remain
later stages. The ARM64
kernel and configuration are now built and recorded; the x86-64 kernel row remains
not-run. Linux host confinement is not implemented, so the helper refuses boot
on Linux. The [original failed evidence](results/libkrun-macos-arm64-stage-a.json)
is retained: it used an unpatched library and a diagnostic kernel without Landlock.

## Build and run on macOS ARM64

Requires installed Rust, Python 3.11+, Zig, Lima and macOS signing tools. Downloaded
artifacts and build output stay under this experiment; project dependencies are
not installed on the host. Use the pinned lockfile:

```sh
rtk proxy python3 experiments/microvm/build_helper.py
rtk proxy python3 experiments/microvm/build_kernel.py
rtk proxy python3 experiments/microvm/build_guest.py
rtk proxy python3 experiments/microvm/smoke.py
```

To include keeper/nono (requires Rust target `aarch64-unknown-linux-musl`):

```sh
rtk proxy rustup target add aarch64-unknown-linux-musl
rtk proxy python3 experiments/microvm/build_keeper_guest.py
rtk proxy python3 experiments/microvm/smoke.py --guest experiments/microvm/artifacts/stage-b/guest.json --keeper
rtk proxy python3 experiments/microvm/ssh_smoke.py
```

The SSH harness generates fresh Ed25519 client and host keys for each instance,
never using the operator's SSH agent or user config. It pins the known host key
before connecting. The private state disk carries a bounded JSON bootstrap at
offset 8192 (`DCSHKEY1`, big-endian u32 length, at most 16 KiB), separately from
the raw-state counter at offset 4096. Keys are loaded and the disk fd closed
before nono and before threads exist; key material is absent from the shared
initramfs and session environment. These are disposable test identities in a
mode-0700 instance directory, with mode-0600 private files; disks and test keys
are retained for diagnosis. This is an experimental fixture, not the production
credential provisioning/rotation design.

Only guest loopback is enabled. There is still no NIC or TSI. The SSH fixture's
nono policy permits TCP connect to 8080; a live 8081 listener supplies the denial
control. The tiny HTTP identity server is a forwarding fixture, not evidence of
the later Redis/Postgres, editor or application-build workloads.

To reproduce the real build/persistence/crash demonstration after the kernel and
helper builds above:

```sh
rtk proxy python3 experiments/microvm/build_workload.py
rtk proxy python3 experiments/microvm/build_keeper_guest.py --workload
rtk proxy python3 experiments/microvm/workload_smoke.py
```

`build_workload.py` uses the same mount-free Linux builder. Its APK closure is
fixed by committed URLs and SHA-256 identities in
`fixtures/workload-packages-aarch64.json`. Fetching precedes explicitly offline
APK installation into the image. `--freeze-inputs` is an explicit repin, never
the normal reproduction path. Input APKs are retained in `packages.tar`. The
source archive is separately pinned in `fixtures/workload-source.json`.
Application inputs and builder tools are recorded; bit-identical filesystem
output is not claimed.

The workload uses four raw disks: runtime probe, private bootstrap/counter,
read-only toolchain and private ext4 data. Both writable disks have exclusive
locks and full sync mode. Private data cannot alias bootstrap/immutable files
or escape its instance directory. Each VM uses 2 vCPUs and 512 MiB. SHA-256 is
optimized in the helper's dev profile so full verification of the 512 MiB image
stays practical; VMM code retains its diagnostic dev profile. Validation and
boot deadlines are bounded at 90 and 120 seconds. This is functional evidence,
not a density or latency benchmark.

To prepare the separate guest-served code-server fixture (after the workload
build), with Node 20+ and Google Chrome installed on the host:

```sh
rtk proxy python3 experiments/microvm/build_editor.py
rtk proxy env PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --prefix experiments/microvm/editor-browser --ignore-scripts --no-audit --no-fund
rtk proxy python3 experiments/microvm/editor_smoke.py
```

The editor builder starts from the hash-pinned workload image and adds a fixed
Alpine runtime APK closure plus code-server 4.145.2 from its pinned npm archive.
It records two local upstream corrections: nested installs use `npm ci`, and the
published shrinkwrap's missing `tslib` peer is fixed to an explicit version and
integrity. Native modules build with LTO disabled, retaining fortify. After
fetching, the builder extracts the source again and reinstalls from the npm
cache in a new network namespace with no network interfaces enabled. It checks
the lockfile hashes and runs Node/code-server inside the exported filesystem
with chroot. Runtime APKs, npm cache, source/patch identities and installed
builder versions are retained; builder tools are not yet a fully hash-pinned
closure, so this does not establish fleet eligibility or bit-identical images.
`--freeze-inputs` explicitly repins runtime APKs.

**Pinned builder closure (2026-11-15).** The tools that execute during the
build are now pinned too. `npm ci` and the native module builds no longer use
packages installed on the Lima system. They run in a chroot that holds exactly
143 SHA-256 pinned APKs
([editor-builder-packages-aarch64.json](fixtures/editor-builder-packages-aarch64.json):
node 24.22.3, npm 11.11.0, gcc 15.2.0, Python 3.12.16, make, headers, BusyBox).
The chroot is entered with `env -i`, and the receipt fails unless the
installed set equals the pin set. The Lima system keeps only orchestration
tools.

Two failures came first, and both are retained:

- **Unrebuildable runtime closure.** One of the 47 runtime APKs pinned on
  2026-11-09, `glib-2.86.3-r0`, had already disappeared from `dl-cdn`. Alpine
  branch mirrors keep only the newest revision, so a hash pin to a mirror URL is
  not durable, and that closure could not be rebuilt. It was repinned (9 of 47
  entries changed). Every APK a build uses is now kept in
  `artifacts/apk-store/` and staged from there, and is still hash-checked.
- **Image that would not boot.** The first image built with the pinned builder
  was exported while its filesystem was still mounted through a recursive bind
  into the chroot. The read-only guest mount refused it (`recovery required on
  readonly filesystem`) on both adapters. Binds are now separate, private and
  explicitly unmounted, and `e2fsck -fn` gates the image.

With image `3681782a…`, the Alpine/npm editor row passes on both native
adapters (`results/{libkrun,hvi}-macos-arm64-editor-pinned-builder.json`).
Still unpinned: the Lima VM image and kernel, the apk-tools that install
runtime APKs into the image, e2fsprogs, and the base workload image's own
builder.

```sh
rtk proxy python3 experiments/microvm/build_editor.py --out experiments/microvm/artifacts/editor-pinned
rtk proxy python3 experiments/microvm/editor_smoke.py --editor experiments/microvm/artifacts/editor-pinned/editor.img [--helper <hvi helper>]
```

**Pinned orchestration (2026-11-16).** The tools that *prepare* the image are
now pinned as well, so nothing is `apk add`ed to the Lima VM any more.
[orchestration/bootstrap.sh](orchestration/bootstrap.sh) runs on the VM and executes only
busybox (by absolute path), sudo and the kernel. It first checks those against
a pinned host contract (kernel 6.18.7-0-virt, busybox-1.37.0-r30, musl,
sudo, linux-virt). It then installs a 52-APK orchestration root with an
`apk.static` taken from a pinned `apk-tools-static`, using keys from a pinned
`alpine-keys`
([orchestration-packages-aarch64.json](fixtures/orchestration-packages-aarch64.json)).
That root holds python3, apk-tools, mount, e2fsprogs, coreutils, util-linux
and tar, and `build.py` runs inside it. The VM's base image is the
digest-pinned one in Lima's own config, and `build_editor.py` refuses to run
if it differs. `--freeze-tools` repins the closure and records the contract.
Resolving pins is the only step that still uses the VM's own apk and python3.
`build_workload.py` takes `--freeze-tools` too. Both pin sets were repinned on
2026-12-31, because Alpine's mirrors no longer serve some of the older package
revisions; the receipts above record the earlier set.

Two failures came first, and both are retained:

- **The contract named busybox, but PATH chose coreutils.** Earlier builds
  had `apk add`ed coreutils to the VM, so `sha256sum -s` resolved to
  coreutils and was rejected. Every bootstrap tool is now named as
  `/bin/busybox <applet>`.
- **apk could not run package scripts in a chroot.** apk 3 runs package
  scripts in a user namespace, and the kernel refuses that to any chrooted
  process (`unshare: Invalid argument`, on every post-install). The
  orchestration root is now entered with `pivot_root` in a private mount
  namespace, whose mounts go away with the process.

As a negative control, a contract with one altered sudo version stops
bootstrap with exit 1 before the orchestration root is touched. Two builds
from identical pins produced different images: `0002dd7d…` from the freeze
run and `9e09a70e…` from the fully enforced run. The output is not
bit-identical. With `9e09a70e…`, the editor row passes on both native
adapters (`results/{libkrun,hvi}-macos-arm64-editor-pinned-orchestration.json`,
receipt `fixtures/editor-aarch64-pinned-orchestration-build.json`).

```sh
rtk proxy python3 experiments/microvm/build_editor.py --out experiments/microvm/artifacts/editor-orchestration
```

**Base workload images reconstructed from the same root (2026-11-16).**
`build_workload.py` now uses the shared orchestration too
([orchestration/](orchestration/): `bootstrap.sh`, the macOS-side staging,
and `freeze.py` for repinning). No compiler runs in that build, only apk
`--no-scripts`, tar, `mkfs.ext4 -d` and python3, so pinning the
orchestration pins the whole builder. The rebuilt images were not
substituted for the published ones. Instead, `--compare-with` loop-mounts
each new image and its published predecessor read-only, and compares every
entry: type, mode, owner, content digest and link target, with times
excluded.

- `toolchain.img`: 3,694 of 3,695 entries match the published `9d3c6a36…`.
  That image is the base of every workload row and the editor's
  `base.img`.
- The Remote-SSH variant: 4,247 of 4,248 entries match `dc3cce42…`.
- `data.seed.img`: identical in both.

The one remaining difference is `var/log/apk.log`. It records the install
command's paths and the apk that ran: `apk-tools 3.0.3-r1` from the VM in
the published images, and the pinned `3.0.9-r0` now. So the published images
are reproducible from pinned inputs, up to times and that log, and the rows
built on them need no rerun. Receipts:
`fixtures/workload{,-remote-ssh}-aarch64-orchestration-build.json`. The
editor build now runs on the same shared module. Its image from that run
(`e42cb13d…`) passed the editor row again on both adapters (raw runs
`runs/20261116-{libkrun,hvi}-editor-shared-orchestration`, not published).

Before it matched, the comparison found two real differences, both caused
by the build now running as root, and both are fixed:

- **Owners.** The fixture tree and the merged `/usr/bin` links belonged
  to root instead of the Lima user (2,183 and 386 entries). One
  `chown -R` now runs after the tree is complete.
- **Modes.** GNU tar running as root kept the archive's 0664 modes, where
  the published build had applied the 022 umask (99 entries). It now
  extracts with `--no-same-permissions --no-same-owner`.

Still unpinned:

- limactl and Virtualization.framework, which copy files and run the VM;
- npm registry content beyond the shrinkwrap integrity hashes.

```sh
rtk proxy python3 experiments/microvm/build_workload.py --out experiments/microvm/artifacts/workload-orchestration \
  --compare-with experiments/microvm/artifacts/workload
```

The editor harness uses 2 vCPUs and 1 GiB for one VM, a read-only editor image
and a private ext4 workspace. Guest nono permits TCP bind/connect on 9090 only
when that editor fixture exists; the host reaches it through SSH over vsock.
The kernel includes inotify. The test-only Playwright dependency stays under
`editor-browser/`; Chrome uses a fresh temporary profile and no operator login.
The probe drives the actual workbench and terminal UI, captures WebSocket frame
counts/screenshots, verifies written files independently through SSH, then
checks persistence before reopening the editor after a cold restart.

To materialize the separately declared Nix closure on Linux and package its
guest (requires the pinned xxHash archive fetched by `build_workload.py`):

```sh
rtk proxy python3 experiments/microvm/build_nix.py
rtk proxy python3 experiments/microvm/build_keeper_guest.py --nix
rtk proxy python3 experiments/microvm/ssh_smoke.py --guest experiments/microvm/artifacts/stage-b-nix/guest.json --workload experiments/microvm/artifacts/nix/toolchain.img --seed experiments/microvm/artifacts/nix/data.seed.img
rtk proxy python3 experiments/microvm/workload_smoke.py --guest experiments/microvm/artifacts/stage-b-nix/guest.json --workload experiments/microvm/artifacts/nix/toolchain.img --seed experiments/microvm/artifacts/nix/data.seed.img
rtk proxy python3 experiments/microvm/editor_smoke.py --guest experiments/microvm/artifacts/stage-b-nix/guest.json --editor experiments/microvm/artifacts/nix/toolchain.img --seed experiments/microvm/artifacts/nix/data.seed.img
```

`nix/flake.nix` and `nix/flake.lock` declare the exact nixpkgs revision and NAR
identity; every evaluation/build refuses lockfile updates. Nix 2.34.9's official
ARM64 Linux bootstrap archive is separately SHA-256 pinned. The mount-free Lima
builder installs it in its own Linux filesystem; macOS Nix is not used. The
builder runs only this trusted fixture recipe, with Nix build sandboxing disabled
inside the dedicated VM; project compilation runs later under guest nono.

The builder verifies source-store content and trust, exports the runtime closure
to a private NAR cache, then creates an empty destination store and imports it
in a network namespace without connectivity. Destination content hashes must
match every source NAR. Only that private import disables signature checks to
accept the locally built, unsigned top-level environment; the receipt records
this explicitly. It does not disable source trust verification or NAR content
verification. `cache.tar` and `closure.json` are retained with the image and
private ext4 seed. This verifies offline materialization from the captured
closure cache, not rebuilding GCC or code-server from source.

The Nix guest adds `/nix` → `/toolchain/nix`, preserving the binaries' native
store references. `/usr` is a link to the declared environment; it does not
import Alpine toolchain binaries. GCC, Redis and the Nix-packaged code-server
therefore come from the flake. Runtime and editor probes record their actual
versions and image hashes separately from the Alpine rows. Builder tools and
filesystem metadata are recorded, not claimed bit-identical; complete fleet
qualification and the x86-64/hvi rows remain separate work.

To reproduce the adaptable-base row after building the immutable workload input:

```sh
rtk proxy python3 experiments/microvm/build_adaptable.py
rtk proxy python3 experiments/microvm/build_keeper_guest.py --adaptable
rtk proxy python3 experiments/microvm/build_keeper_guest.py --adaptable --setup-window
rtk proxy python3 experiments/microvm/adaptable_smoke.py
```

`fixtures/adaptable-recipe-aarch64.json` fixes the baseline image identity,
native source and all package-manager/dependency APK URLs and SHA-256 hashes.
`--freeze-inputs` explicitly resolves new pins; normal reproduction never
repins them. `packages.tar` retains the archives. The Linux builder adds only
the package manager to the immutable baseline; the native development package
remains uninstalled until guest setup. The seed is an empty 768 MiB ext4 disk;
instances use 2 vCPUs and 512 MiB. The host checks recipe/image/seed consistency
before starting any guest. The setup protocol is an experimental PID 1 contract,
not a change to the keeper or the public devcroft CLI.

The guest has a separate workspace and lockfile. The build uses installed Zig
for both Rust linking and native dependencies, and disables Rust's duplicate
self-contained CRT. The guest receipt records all reused keeper source hashes,
guest entry point, lockfile, compiler version and BusyBox input/output identities.
Only the keeper environment-name filter moved out of host lifecycle code;
native session behavior and the public activation constants remain unchanged.

`build_helper.py` fetches the exact Git revision into ignored artifacts, applies
the reviewed patch series and verifies the complete effective diff before building and
signing. The helper embeds the patch hashes in its provenance. `--from CHECKOUT`
can seed this from an existing repository at the pin. The source tree is not a
modified global Cargo cache.

`build_kernel.py` uses a dedicated pinned Alpine builder image with 4 vCPUs,
4 GiB RAM and no host mounts. Source and build files live in a 3 GiB guest tmpfs;
the source archive is SHA-256 pinned against kernel.org. Build time is bounded to
15 minutes. It copies out Image/config/toolchain metadata, then stops the builder.
The source and output identities are fixed in the build receipt; installing tools
from Alpine repositories is not a bit-reproducible toolchain guarantee. Builder
disks remain in its dedicated `LIMA_HOME` unless explicitly removed.

`fetch_kernel.py` remains available for the older diagnostic fixture, using its
committed OCI digests. It does not produce the default Landlock kernel. No kernel
binary is committed or included in devcroft's package.

The smoke process must run outside an enclosing Seatbelt sandbox, since macOS
refuses a second `sandbox_init`. When running from a sandboxed coding agent,
request escalation for the smoke command. The helper still installs its own
deny-default profile; there is no `--no-sandbox` switch.

`smoke.py` creates a mode-0700 temporary instance with private state, bounds logs
to 1 MiB per stream, applies readiness/control/shutdown deadlines and reaps its
owned process group on failure. It retains the disk for diagnosis and writes
launch records, logs and results under `runs/`. These local diagnostic instances
contain no imported projects or credentials. The helper strips inherited FDs
above stdio and locks the state disk against concurrent use. Launch artifacts
must be trusted experiment-owned inputs, outside the writable instance directory;
hashes identify bytes and are not authorization for arbitrary untrusted kernels.

## Checks

```sh
rtk proxy cargo fmt --manifest-path experiments/microvm/libkrun/Cargo.toml --check
rtk proxy cargo clippy --manifest-path experiments/microvm/libkrun/Cargo.toml --locked --offline -- -D warnings
rtk proxy python3 -m unittest discover -s experiments/microvm -p test_stage_a.py -v
rtk proxy python3 -m unittest discover -s experiments/microvm -p test_adaptable_recipe.py -v
rtk proxy cargo test --manifest-path experiments/microvm/guest-keeper/Cargo.toml --locked
```

The fifteen interface tests exercise the compiled helper: patch provenance, input corruption, input
aliasing, writable-scope overlap, unknown network fields, private directory
permissions, resource bounds, oversized records and distinction between input
validation and runtime qualification, occupied endpoints/dangling symlinks,
paired workload/data disks, private-data scope/aliasing, and exclusive locks.
The interface tests require a built helper and do not silently skip. The guest
workspace runs 28 tests: the existing keeper/SSH tests, the authentication
regression and bounded bootstrap/framing/truncation tests. Confinement probes run
in separate processes inside `smoke.py`
because Seatbelt entry is irreversible and process-wide.

The initial keeper evidence records the then-existing macOS compilation failure
from host lifecycle references to Linux-only `fleet::init`. Commit `ad92513`
fixed that independently. Revalidation on 2026-11-08 passed all 438 library tests
(including the 21 keeper tests) and native `cargo clippy --all-targets` with
warnings denied. Socket tests ran outside the coding agent's enclosing sandbox.
The original experiment receipt remains a historical record of its run.

## Transport finding

At libkrun `6151710`, `src/devices/src/virtio/vsock/unix_proxy/unix.rs` maps a
zero-byte host `recv()` to `RecvPkt::Close`. In `unix_proxy/mod.rs`, `recv_pkt()`
then sets `ProxyStatus::Closed` without emitting the corresponding guest-facing
shutdown packet. The observed guest read does not return EOF before its timeout.
The local [patch](patches/libkrun-vsock-host-half-close.patch) distinguishes EOF
from transport failure, emits `VSOCK_OP_SHUTDOWN` with SEND only, stops polling the
exhausted host input and retains the guest-to-host response direction. It is
tested with data pending across the credit window, EOF response, reconnect and
guest shutdown. This is a devcroft experiment patch, not an upstream-merged fix;
its hash and source revision are part of every new report.
A second local [patch](patches/libkrun-vsock-host-backpressure.patch) keeps
host writes from blocking the vsock queue thread; see
[session output backpressure](#session-output-backpressure-and-a-libkrun-vsock-stall-2026-11-20).

Pins, enabled features, verified APIs and patch inventory live in
[upstream.json](fixtures/upstream.json). Code inspection confirms that macOS
`start_threaded()` enters the vCPU run loop during `build()`; `run()` is already
too late for applying host confinement.

The experimental code is Apache-2.0. libkrun and hvi are separate Apache-2.0
upstreams. The downloaded Linux kernel has its own GPL obligations and provenance;
this directory does not distribute it. The experiment's additional dependencies
are recorded in its own lockfile and are not part of devcroft's release graph.

The first full density attempt (`runs/20261110-native-density-v1`) is excluded
from comparison: relative observer waits accumulated macOS timer coalescing,
leaving 233–234 samples per 60-second idle window. Thresholds are unchanged.
Absolute monotonic deadlines passed four complete 60-second windows on both
adapters with 240 samples each. Raw clocks and interrupted samples are retained;
see `results/macos-arm64-density-cadence-calibration.json`.

### Real agent startup and guest TLS

The owner selected both Codex and Claude Code. `agents/flake.nix` and its lock
reuse the fixed nixpkgs revision in a separate closure: Codex 0.147.0 and Claude
Code 2.1.228, 129 NAR paths, verified and reconstructed in an empty offline
store. `build_agents.py` leaves the baseline Nix image unchanged and removes only
verified reconstruction intermediates from the dedicated builder. Build/closure
receipts are in `fixtures/agents-aarch64-{build,closure}.json`.

`build_keeper_guest.py --agents` packages a separate guest. It gives Bun read-only
access to the exact guest `/dev/urandom` device, enables only loopback TCP 443,
and mounts immutable hosts aliases for the two API names before the keeper
applies nono. An explicitly opted-in SSH reverse listener maps this port to one
fixed vendor:443 through the trusted OpenSSH controller. The three VMM vsock
ports, no-NIC configuration and host Seatbelt boundary are unchanged. Ordinary
keepers pass `None` and refuse reverse forwarding, covered by a protocol test.

`agent_probe.py` measures five fresh SSH/CLI sessions in one prepared 2-vCPU,
1024-MiB VM per adapter. Codex `turn.started` and Claude `system/init` events are
timestamped before the host reads the actual vendor's dummy-key 401. All twenty
startup samples passed the original five-second limit. These are initialization
and transport checks, not completed authenticated agent tasks or concurrent
agent-density measurements. Evidence: `results/{libkrun,hvi}-macos-arm64-agent-start.json`;
the frozen method is `fixtures/agent-start-protocol.json`.

TLS is verified inside the guest against the Nix CA bundle. Both real CLIs also
reach a live local endpoint using the correct vendor SNI and a self-signed
certificate. Codex sends an unknown-CA alert. Claude finishes the cryptographic
handshake but closes without application bytes and reconnects; the controller
stops this negative probe after five seconds. Adding only the public test CA to
that child process makes the exact same endpoint receive application bytes,
providing the positive control. No real credentials are used. Wrong/dynamic/
wildcard reverse ports are refused and OpenSSH cancellation removes the guest
listener. Earlier failed/ineffective calibrations remain labelled in
`results/macos-arm64-agent-calibrations.json`.

### Native observer reliability and capacity controls

`measure_macos.c watch <controller-pid>` now owns its 250-ms absolute Mach
deadlines, runs in an independent session and writes complete native snapshots.
Only the small observer requests user-initiated QoS; VMM priorities are unchanged.
Python records independent phase markers and supervises instance liveness. Raw
monotonic/wall clocks, per-PID usage-call time, descendant-enumeration time and
output-flush time remain available. Seven snapshots persisted while the owned
controller process group was stopped for two seconds; this is not a host-suspend
qualification. `native_observer_probe.py` reproduces that control.

The v2 collection is retained with 54 recorded cases, including cadence failures
at four VMs. The first native eight-VM calibration also hit the host storage
reserve. Only regenerable Cargo caches inside experiment targets were removed;
four native/guest executable hashes were unchanged. After recovering about
6 GiB, both eight-VM fixtures passed their build and two complete idle windows
with 240 samples each. Evidence: `results/macos-arm64-native-sampler-calibration.json`
and `macos-arm64-compilation-cache-cleanup.json`. A fresh comparison uses the
revised collector on all configurations; earlier attempts stay excluded.

Before each cohort, headroom now covers the original 2-GiB host reserve plus
configured guest RAM and the private disks' logical capacities. Density and
materialization runners share an exclusive builder lease. This changes the
measurement safeguards, not the owner's 4096-MiB/600-s/5-s/8-GiB limits.

`summarize_density.py` preserves missing and failed rows, reports cohort
minimum/median/maximum, and never treats the SSH marker as actual agent startup.
`storage_overlap.py` separately accounts for 111 common NAR paths in the baseline
and agent closures without assuming APFS deduplication between raw images. The
Linux hvi ordering audit remains a source finding, not a runtime exploit claim:
`results/hvi-linux-ordering-audit.json`.

`cold_prepare.py` prepares a separate agent image from downloaded immutable
inputs in a fresh, network-isolated builder namespace and verifies it in a real
guest. It refuses to run during density collection or calibration. Its frozen
scope is `fixtures/cold-preparation-protocol.json`; cold preparation has not
passed until its timed clean verification result exists.

`finish_native.py --density-run runs/<collector> --out runs/<continuation>`
waits for that collector's final report and exclusive lease release, then
publishes the density summary, runs clean preparation, and exercises SSH-client
loss, helper pause/resume, keeper death and helper termination for each adapter.
The fault probes retain a live sibling and verify existing builds/acknowledged
Redis keys after recovery. Session cleanup checks the guest PID's start time;
a failed SSH connection is never counted as a reaped process. Physical host
suspend and PID 1 death stay explicitly not-run. Independent phase failures
remain visible and do not prevent collecting the other adapter's evidence.
The continuation's `report.json` identifies its current phase; a waiting/running
controller is not a completed evaluation or production approval.

The complete native comparison is now retained in
`results/macos-arm64-density.json`: all 180 Alpine/Nix launch/build/idle cases
passed, and every measured runtime-memory/storage row meets the original
limits. Clean offline agent-closure preparation took 68.24 seconds, or 117.69
seconds including clean guest verification, against the accepted 600-second
limit (`results/macos-arm64-cold-preparation.json`). These measurements used the
original guest artifacts; later guest changes do not inherit the full matrix.

The first fault runs found the same SSH lifecycle failure on both adapters:
after abrupt client transport loss, the guest command stayed alive. The failed
`results/{libkrun,hvi}-macos-arm64-faults.json` records are retained. Helper
pause/resume, keeper death/cold recovery and helper SIGTERM/cold recovery passed,
including existing builds, 32 acknowledged Redis keys, live sibling identity
and helper/endpoint cleanup. That finding prompted the follow-up below.

The follow-up keeper fixes SSH loss by dropping a per-session cancellation guard
on whole-connection loss as well as channel close. The worker owning the child
sends TERM, retains the unreaped group leader through the two-second grace
period, then sends KILL before reaping; delayed cleanup never signals a PID
after it was reaped. Stdin EOF remains a half-close. Both final native fault
rows pass all four scenarios; initial failed reports remain unchanged. Their
follow-ups are `results/{libkrun,hvi}-macos-arm64-faults-ssh-fix.json`.

Local validation passes 442 library tests and warnings-denied all-target Clippy.
New tests exercise pipe/PTY raw transport loss, pipe/PTY channel close with TERM
ignored, a fresh session on the surviving connection, and 128-KiB buffered output
before exit status after stdin EOF. A separate native macOS direct-russh-client
burst echo diagnostic timed out on both the original and corrected servers; it
remains an open duplex/backpressure finding, rather than being counted as a new
regression or a passed Linux guest fixture. Raw before/after logs are retained
under `runs/20261111-ssh-lifecycle-validation`.

`build_keeper_guest.py --out <directory>` and `fault_probe.py --guest <receipt>`
allow validating new guests without overwriting the original density artifacts.
The 180-case comparison and cold-preparation timing therefore continue to
identify their original binary hashes; they do not silently qualify a later
keeper build.

`storage_infrastructure.py` records global preparation/compiler/evidence costs
separately from deployed VM storage. The stopped kernel/materializer builder's
disk currently has 13.49 GiB allocated. Charging that builder to one environment
already exceeds the original 8-GiB limit before runtime or downloads are added.
It also contains kernel-building and multiple-fixture infrastructure; a minimal
per-project materializer has not been measured. This prevents treating the
successful ~2.05-GiB deployed-runtime subtotal as a complete E5 storage pass.

Final post-fix regressions retain fresh OpenSSH/keeper/SFTP/PTY/forwarding runs
and five Codex/Claude sessions each on both adapters. All twenty initialization
samples are below 1.52 seconds, with vendor TLS/401 and live certificate controls:
`results/{libkrun,hvi}-macos-arm64-agent-start-ssh-fix.json`. These use the final
keeper hash, while the original density/cold-preparation receipts retain theirs.

TLS calibration found that a newly generated certificate's default `notBefore`
could be later than the guest's wall clock. The local test now records both
clocks, refuses skew above one hour, explicitly covers both in its short validity
interval and independently verifies hostname, server purpose and dates with the
public test CA at both clocks. It requires OpenSSL supporting explicit validity
dates and records its actual path/version. Expiry alerts no longer count as a
CA-rejection witness. The real CLIs keep TLS validation enabled; neither clock
nor vendor trust is changed. Guest clock synchronization remains a product
qualification item, especially for suspend/resume.

### Controller separation and private preparation follow-up

The current harness stores client keys, host pins, launch records and SSH master
sockets in a separate short mode-0700 controller directory. The VMM runtime
directory contains disks and the three permitted endpoints. Launch validation
requires a private, singly linked record at its absolute canonical path outside
the writable instance subtree. Symlink/hardlink and public-permission variants
are rejected before boot. Future density accounting includes both directories.

`controller_probe.py` passes on both native macOS ARM64 adapters: six protected
targets refuse read/write access, a live controller socket refuses a new
connection after confinement, and allowed runtime/file/thread/Unix controls
continue to work. Two real builds and Redis services survive a cold restart.
The complete OpenSSH and actual CLI/TLS regressions also pass with the new
layout. Evidence: `results/{libkrun,hvi}-macos-arm64-controller-*.json` and
`{libkrun,hvi}-macos-arm64-controller-separation.json`.

The fresh private materializer now passes independently of the original
development builder: **186.38 seconds** including clean guest verification and
**6.59 GiB** retained for one complete environment. See
`results/macos-arm64-minimal-private-preparation.json`. The total includes the
entire stopped builder namespace, downloaded base/NAR/bootstrap/APK inputs,
exported images and receipts/logs/sources, common kernel/helper/guest inputs and
private guest/controller files. It does not amortize the builder across an
invented fleet size. The original 13.49-GiB observation remains retained.

`prepare_minimal_inputs.py` publishes a fixed trusted input bundle with receipts.
`minimal_prepare.py` starts a fresh builder without host filesystem shares with its own user and Nix
store, installs fixed tools and reconstructs without external interfaces inside
the materialization namespace. It re-evaluates the locked definition and checks
all 129 NAR hashes against the publication. A 512-MiB compressed-cache tmpfs and
2-GiB destination-store tmpfs fit within its declared 4-GiB guest allocation;
guest memory is captured before unmount. The builder stops before verification
in the confined runtime VM. Verification also compiles/tests upstream xxHash,
checks 2,048 files, writes/verifies 32 Redis keys and exercises both real CLIs.

This is downloaded-input closure materialization from a trusted publication,
not a full source rebuild or independently re-established vendor-signature
trust. The temporary Lima builder runs a fixed trusted recipe; production
confinement for hostile preparation code remains separate. Original density
measurements retain their original helper/guest hashes and do not qualify these
later artifacts automatically.

Retention evidence is in `results/macos-arm64-preparation-retention.json`.
Exported duplicates and unreferenced build dependencies were reclaimed only
after protecting the fixed closures/source/Nix roots. Remote traces were
removed only after comparing each file with the host archive. Guest fstrim did
not substantially reduce physical host allocation, which remains recorded.
Regenerable Cargo intermediates were then reclaimed under build-directory locks;
the five protected runtime executable hashes were unchanged. Runtime images and
all host diagnostic archives remain retained.

The revised assessment is `results/macos-arm64-evaluation-assessment-v2.json`.
It records these two closed experimental gaps while preserving the original
assessment and its failed full-builder storage observation. Production adoption
remains unapproved; trusted preparation, missing native platforms and the
remaining SSH/fault controls still have explicit limits.


### Consumed-input SSH window prototype

Both native macOS ARM64 adapters pass binary OpenSSH echo at 128 KiB and
16 MiB, with exact hashes and nonzero exit status, using the same fixed guest.
A nonreading command throttles input while another channel on the same SSH
master remains usable. Killing the master/proxy transport reaps the original
command identity; a new connection works and owned helpers/endpoints are
removed. Evidence: `results/{libkrun,hvi}-macos-arm64-ssh-flow-control.json`.
These are functional samples, not agent-start or density measurements.

The earlier bounded stdin queue rejected valid fast input. The replacement
returns receive-window credit only after writing to the child's stdin. Tiny
frames coalesce into bounded chunks. A channel write half respects the remote
stdout window, and connection/channel loss interrupts that wait and releases
output pumps. Control credits bypass the application-output backlog.

This is an isolated fork in `guest-keeper/src/ssh_server.rs`, derived from the
recorded production server, plus vendored russh 0.62.5. Production adopted both
on 2026-11-20. The root crate now depends on `vendor/russh` (`devcroft-russh`),
whose source is this fork plus "Modified by" lines. `src/ssh/server.rs` is this
keeper fork without its experimental header. The copies here stay pinned for
guest builds. `fixtures/ssh-consumption-windows.json`
records the upstream crate checksum, 84 vendored input hashes and reconstructible
patches. `freeze_ssh_sources.py` deliberately refreshes these pins; guest builds
verify them before compilation. The extra input worker per active session and
patch maintenance need qualification before any production port.

The trusted host ProxyCommand now moves both socket directions independently;
the previous single `nc` proxy stalled in the native large-duplex calibration.
Readers drain the multiplex master's stdio to actual EOF rather than stopping
at the mux client's earlier exit notification. No real credentials are used.

Failures remain in `results/macos-arm64-ssh-flow-calibrations.json`. The pinned
russh library passes 154 unit tests, the keeper passes warnings-denied all-target
Clippy, and the explicit native OpenSSH 16-MiB test passes. At that checkpoint,
the direct-russh unpaced multiplex diagnostic still intermittently stalled;
the full native keeper suite was not claimed clean. A common macOS PTY test also
returned empty output once. Upstream strict library Clippy reports two unchanged
saturating-arithmetic style findings. The original 180-case density and private
preparation reports retain their older binary/source hashes.


### SSH duplex and queued-credit follow-up (2026-11-13)

The isolated russh fork now queues sealed output behind a cancellation-safe
partial-write cursor. Its client and server continue reading packets while the
socket is blocked. Application producers stop at a 256-KiB soft threshold;
control replies retain a bounded reserve, with an 8-MiB cap on queued buffer
capacities. Staged plaintext also counts toward application backpressure.
Cipher state, packet order, half-close and final disconnect output are retained.

Window adjustments now add only the newly received credit, capped by the
protocol window, preserving credit already reserved by messages awaiting the
session loop. Previously, replacing that credit with the absolute protocol
window could grant queued bytes twice and stall unrelated channels behind
pending data. The regression sends unpaced input directly through russh at
128 KiB and 16 MiB, without echo-based application pacing.

The follow-up passes all 36 keeper tests including native OpenSSH, all 157 russh
library tests, and five integration tests for backpressure, channel streams and
strict rekeying. The unpaced duplex and nonreading-stdin multiplex regressions
each pass ten consecutive runs. Keeper all-target Clippy passes with warnings
denied. Russh library Clippy passes with only the pre-existing
`manual_saturating_arithmetic` lint allowed; strict mode still reports its two
unchanged upstream findings. Evidence and source hashes are recorded in
`results/macos-arm64-ssh-wire-validation.json`; earlier failures remain retained.

Fresh native OpenSSH VM proofs use the separately built, pinned guest in
`artifacts/stage-b-nix-wire-v2`. Their results are
`results/{libkrun,hvi}-macos-arm64-ssh-wire-progress.json`. The probe now retains
its post-transport-loss process-reaping and new-connection checks in the result
row itself, alongside exact transfer hashes and owned-resource cleanup.
These close the direct-client diagnostic for this experimental fork. Production
porting, physical host suspend, PID 1 death, and a repeated density/preparation
matrix for this new binary remain outside this validation.

### Controlled PID 1 death and recovery (2026-11-13)

`build_keeper_guest.py --nix --pid1-exit-probe --out <separate-directory>` builds
an explicit fault fixture. Its compile-time-only branch accepts exactly
`TEST PID1 EXIT 86` on the administrative control channel and calls `_exit(86)`
without synchronizing or shutting down the guest first. Ordinary builds omit
the branch. The builder refuses to overwrite an existing guest with this fixture.

Run `fault_probe.py --adapter <libkrun|hvi> --guest <fault-receipt>
--control-guest <ordinary-receipt> --pid1-exit --out <new-run>` to add init death
to the existing four fault cases. The two receipts must match init source,
keeper, shell and runtime hashes, with distinct initramfs hashes and opposite
hook settings. The ordinary sibling must refuse the exact exit command and
remain responsive; the enabled fixture must refuse three non-fixed commands.

Both native macOS ARM64 adapters pass all five cases, across ten total boots.
The console records the actual `Attempted to kill init!` panic with exit code
`0x00005600`. Helpers terminate without a host kill; owned endpoints are removed,
existing compiled outputs and 32 acknowledged Redis keys recover without
rebuilding, and the live sibling retains its Redis identity/data. The paired
builds pass C warnings-as-errors; 38 Python tests cover opt-in guards and existing
framing, recipe and launch validation. Evidence:
`results/{libkrun,hvi}-macos-arm64-faults-pid1.json` and
`results/macos-arm64-pid1-fault-validation.json`.

The test also exposes a lifecycle distinction. At the pinned libkrun HVF backend,
PSCI reset and poweroff both become `Shutdown`; the PID 1 panic returns helper
status zero, just like clean shutdown. hvi exposes `SystemReset`, which this
helper reports as an error with status one. A controller cannot classify clean
shutdown from a zero helper status alone; it needs correlated shutdown intent,
acknowledgement and process identity. This remains a production integration gate.

The revised assessment is `results/macos-arm64-evaluation-assessment-v3.json`.
It closes the explicitly scoped duplex and PID 1 gaps while retaining previous
results and their exact artifact generations. Physical host suspend, other native
platforms and renewed density/preparation/CLI-start qualification for the latest
keeper remain open. Production adoption remains unapproved.

### Interrupted adaptable setup and atomic publication (2026-11-13)

The unfinished follow-up recovered from another agent reproduced two setup
failures on both native adapters. Interrupting baseline creation before its
publication left the private base unbootable. Interrupting the package install
before its recipe marker exposed a partial package/header/marker signature to
ordinary sessions. Those captures remain in
`results/{libkrun,hvi}-macos-arm64-setup-interruption-before.json`. Their harness
status records successful reproduction; `atomic: false` is the failed setup gate.

The corrected setup removes unpublished staging trees on startup, copies the
baseline into `rootfs.next`, installs the pinned offline recipe there, and syncs
its completed contents and marker. `renameat2(RENAME_EXCHANGE)` publishes the
prepared tree in one exchange. The old baseline remains under `rootfs.next`
until it can be discarded, including on the next boot after an interruption.

Build separate runtime, setup and fault guests with `python3 experiments/microvm/build_keeper_guest.py
--adaptable --out <directory>`, adding `--setup-window` for setup and both
`--setup-window --setup-fault-probe` for the disposable fault fixture. The fault
builder refuses to overwrite an existing guest. Its five one-time, synchronized
stalls are absent from ordinary runtime/setup binaries.

`python3 experiments/microvm/setup_interrupt_probe.py --mode atomic --runtime-guest <directory>
--setup-guest <directory> --fault-guest <directory> --out <new-run>` exercises
baseline copy, recipe staging, package installation, marker creation and the
directory exchange. Select hvi with
`--helper experiments/microvm/hvi/target/debug/devcroft-hvi-spike`.
The harness verifies fixture roles and pinned recipe/input/seed identities,
holds the exclusive native-runner lease, snapshots its sources, and removes
owned helpers, endpoints, private disks and controller directories.

Fresh reviewed runs pass all five interruptions on each adapter, across 26
boots. The observed signature is baseline at the first four points and applied
after the exchange. Four recovered dependency/build hashes match a fresh
uninterrupted reconstruction on each adapter. Earlier five-boot ordinary
adaptation/reconstruction regressions are also retained: their kernel, helper,
boot artifacts, inputs and seed match these builds exactly, so they are reused
without being counted as new repetitions. All 57 Python tests pass.

Evidence is in `results/{libkrun,hvi}-macos-arm64-setup-interruption-atomic.json`,
`results/{libkrun,hvi}-macos-arm64-adaptable-atomic.json`, and
`results/macos-arm64-setup-interruption-validation.json`. The five fixed stalls
sync before SIGKILL and the host page cache survives. They do not establish
arbitrary mid-write timing or physical host power-loss durability. Classification
checks the fixed package/header/marker signature and four final artifact hashes,
rather than whole-filesystem equivalence. Peak storage from the extra staging
copy still needs measurement. The updated assessment is
`results/macos-arm64-evaluation-assessment-v4.json`; production adoption remains
unapproved.

### Staging storage observations (2026-11-13)

Add `--measure-storage` to the atomic interruption probe with freshly built
`setup_storage_schema=1` fault fixtures. The test-only init reports `statvfs`
counters at each synchronized stall. Ordinary recovery and final verification
query the same filesystem through BusyBox `stat`. A host sampler requests a
20-ms interval over the private image/state/controller files, preserving its
sample count, actual maximum sample gap, first/final allocation and observed
maximum. The storage marker is absent from ordinary setup/runtime binaries.

Both adapters pass the five interruption/recovery points again, across 26 new
boots, with 64 Python tests passing. Guest used space reaches 363.5 MiB at the
measured staging checkpoints and returns to about 182.0 MiB after final recovery.
The observed host private-file maximum is 413.2 MiB on libkrun and 413.6 MiB on
hvi in the repeated-interruption fixture. At the matched staged-copy recovery
checkpoint, guest used space decreases but host allocation does not. Guest free
space therefore cannot substitute for host allocation in admission accounting.

Evidence: `results/{libkrun,hvi}-macos-arm64-setup-storage.json` and
`results/macos-arm64-setup-storage-validation.json`. These are filesystem-wide
guest counters and sampled host regular-file allocations, not isolated copy
bytes, a bound on sub-interval peaks, or unique APFS extent/snapshot accounting.
The common runtime, toolchain/downloads, preparation builder, compiler/evidence
storage and the proposed companion VM are excluded. This subtotal does not
qualify the complete 8-GiB storage gate or transfer the older materializer's
result to this fixture. The updated assessment is
`results/macos-arm64-evaluation-assessment-v5.json`; production adoption remains
unapproved.

### Cooperative stop receipts and zero-status panics (2026-11-13)

The experimental guest now supports `SHUTDOWN <boot-generation> <nonce>` and
replies `SYNCED <boot-generation> <nonce>` only after `sync()`. The nonce is 64
lowercase hex characters and serves freshness/correlation, not authentication.
Wrong generations and malformed tokens are refused without stopping the guest.
The legacy `SHUTDOWN`/`BYE` exchange remains supported, with its reply also moved
after sync. Fresh receipts advertise `shutdown_receipt_schema=1`.

`stop_receipt.py` keeps the expected helper PID and native kernel creation
identity, guest boot generation, stop intent and nonce. A reply must match the
prepared intent and helper identity exactly. At this checkpoint a matching sync
reply plus the owned child's zero exit yielded the prototype's `orderly` result.
The post-ack follow-up below exposes a counterexample and adds a backend exit
qualification requirement. Explicit host termination remains `forced-stop`. Native
creation identity comes from the existing `artifacts/measure-macos` observer;
the report retains its executable hash, source snapshot and query output.

Run `python3 experiments/microvm/stop_probe.py --adapter <libkrun|hvi>
--guest <fresh-pid1-exit-receipt> --control-guest <fresh-ordinary-receipt>
--out <new-run>`. Build the separate Nix guests as in the PID 1 follow-up.
Only the exit fixture accepts `TEST PID1 ARM STOP`, which injects a real
init-death panic after a valid shutdown request reaches PID 1 but before sync
and acknowledgement. The ordinary live sibling refuses both exit-test commands.

Both adapters pass six final cases, across twelve new boots: panic with no
intent, panic during an accepted stop before acknowledgement, correlated clean
stop, stale real acknowledgement/wrong-generation/malformed/PONG refusals, host
forced stop, and correlated clean stop after another boot. The libkrun panics
still return zero and are classified as crashes; hvi returns one. Existing
build outputs and 32 acknowledged Redis keys recover, while sibling helper and
Redis identities survive. All 74 Python tests pass, including synthetic PID
reuse, stale receipts and response bounds. Evidence:
`results/{libkrun,hvi}-macos-arm64-stop-receipts.json` and
`results/macos-arm64-stop-receipt-validation.json`.

This is a cooperative fixture sync contract. It does not attest a guest's
truthfulness or qualify a failure after a valid acknowledgement, companion
service stop/unmount, offline filesystem checks, persistent supervisor recovery
or host power loss. Native fixtures retain their private diagnostic disks and
controller directories; helper/endpoint cleanup is verified. The raw backend
ambiguity and production integration gate remain explicit in
`results/macos-arm64-evaluation-assessment-v6.json`.

### Trusted VS Code Remote-SSH row (2026-11-14)

VS Code Remote-SSH is reported only as a separately labelled **trusted** row: its
server and extensions run on the remote and can drive the local client, so it
never stands in for the untrusted terminal or guest-served editor paths. The
probe uses an isolated VS Code (own user-data and extensions directories,
copied from the installed Remote-SSH), disables workspace trust and allows the
project's folder-open task, all stated in the result.

The guest has no network, so the trusted host harness stages the CLI and server
archives for VS Code's commit, SHA-256 pinned in
[vscode-remote-ssh-aarch64.json](fixtures/vscode-remote-ssh-aarch64.json), where
the installer and CLI look for them. A fixture-only keeper feature
(`remote-ssh-fixture`) adds exactly one guest-loopback port, 9091, which
`remote.SSH.serverPickPortsFromRange` pins. Ordinary guests do not have it.

Neither existing guest could run it, and both failures are recorded rather than
patched over: the minimal Alpine guest has no `bash` (`NoBash`), and the Nix
closure has neither a glibc loader the prebuilt server can find nor a musl one
(`LinuxPrereqs`). The qualifying fixtures are explicit:

- **Nix** (`nix/remote-ssh/flake.nix`): the closure adds a `vscode-server-sysroot`
  link farm (glibc plus libstdc++; `buildEnv` links none of glibc's `lib/`),
  `patchelf`, `getconf`, `procps` and `which`. The fixture guest's keeper
  environment carries VS Code's documented `VSCODE_SERVER_CUSTOM_GLIBC_*`
  variables, so the server's node is rewritten to the closure's own loader.
- **Alpine** (separate APK pin set): adds `bash`, `alpine-release` and
  `musl-utils`, and recreates BusyBox applet links under a merged `/usr`,
  because APK `--no-scripts` skips the BusyBox trigger and the guest's `/bin` is
  its initramfs.

On both native adapters and both fixtures, the folder-open task compiles and
runs a C program in the remote terminal about 14 seconds after launch; SSH
reads verify its output and an exported AArch64 ELF. After a cold restart the
installed server is reused (`Found existing installation`, no download), the
first session's output and binary hash are unchanged, and a second folder's
task runs. Reopening the *same* folder does not rerun its folder-open task:
VS Code's persisted remote state under `data/User` and `data/Machine` suppresses
it (diagnostic runs in the findings file), so a second folder proves the
reconnect without deleting that state.

```sh
rtk proxy python3 experiments/microvm/build_nix.py --definition experiments/microvm/nix/remote-ssh \
  --out experiments/microvm/artifacts/nix-remote-ssh --required-binary bash --required-binary patchelf \
  --required-binary getconf --required-binary ps
rtk proxy python3 experiments/microvm/build_workload.py --pins experiments/microvm/fixtures/workload-remote-ssh-packages-aarch64.json \
  --out experiments/microvm/artifacts/workload-remote-ssh --extra-package bash --extra-package alpine-release \
  --extra-package musl-utils --merge-bin-into-usr
rtk proxy python3 experiments/microvm/build_keeper_guest.py --nix --remote-ssh-fixture --out experiments/microvm/artifacts/stage-b-nix-remote-ssh
rtk proxy python3 experiments/microvm/build_keeper_guest.py --workload --remote-ssh-fixture --out experiments/microvm/artifacts/stage-b-remote-ssh
rtk proxy python3 experiments/microvm/make_seed.py --mib 3072 --out experiments/microvm/artifacts/seed-3g/data.seed.img
rtk proxy python3 experiments/microvm/remote_ssh_probe.py --fixture nix --guest experiments/microvm/artifacts/stage-b-nix-remote-ssh \
  --toolchain experiments/microvm/artifacts/nix-remote-ssh/toolchain.img [--helper <hvi helper>]
```

The extension's own download and terminal-driven `scp` path is not qualified:
its copy never completed although the identical command run by hand did, and it
is not attributed. Marketplace extensions, Copilot/agent-host features, git and
telemetry are offline or unavailable. Evidence:
`results/{libkrun,hvi}-macos-arm64-remote-ssh-{nix,alpine}.json` and
`results/macos-arm64-remote-ssh-findings.json`. Linux/x86-64 hosts and fleet
eligibility remain unqualified.

The [Remote-SSH reconciliation](results/macos-arm64-remote-ssh-validation.json)
checks these four retained other-agent runs (eight boots/eight editor sessions)
against their raw reports, exported binaries, persisted first-session output,
artifact/archive hashes and extension manifest hashes. It adds no new native
repetitions. Both Alpine receipts retain three earlier builder/init source
hashes; the Nix receipts match the current files. These differences are listed
explicitly rather than relabelling earlier results as current-source tests.
Complete extension trees and the complete editor builder closure are not pinned
by manifest/archive checks. Assessment v7 incorporates this trusted row and
preserves the earlier measurements, missing platform rows and production no-go.

#### Pinned extensions and current-source rerun (2026-11-15)

The probe no longer copies extensions from the user's `~/.vscode/extensions`.
It downloads Remote-SSH 0.128.0, Remote-SSH Edit 0.87.0 and Remote Explorer
0.5.0 as VSIX packages, pins each package's SHA-256 and content digest in
[vscode-remote-ssh-aarch64.json](fixtures/vscode-remote-ssh-aarch64.json), and
installs them into the isolated profile with `code --install-extension`. Every
installed file is then compared with the package. VS Code's installer makes
exactly two changes: it copies `extension.vsixmanifest` to `.vsixmanifest`, and
it adds a `__metadata` object (install timestamp, size, target platform) to
`package.json`. Anything else fails the run. The 2026-11-14 copies match the
same content today, which is consistency, not proof of yesterday's tree.

Two settings were added to the isolated profile. Both are recorded in each report:

- `chat.disableAIFeatures=true`: an empty 1.146 profile opens Copilot sign-in
  dialogs over the window.
- `remote.unsupportedConnectionChoice.ssh-remote+rsvm=true`, written to the
  profile's application storage before launch. This is a trusted setting. The
  Nix server runs through the custom-glibc route, so the workbench asks whether
  to connect to an unsupported OS, and Cancel or Esc reopens the window without
  the remote. On 2026-11-15, while an operator answered dialogs, three Nix
  second sessions connected but never ran their task. With Allow pre-recorded,
  all four rows passed.

All four rows were rerun from current sources, sequentially and under a shared
lock: guests rebuilt as `stage-b-{nix-,}remote-ssh-v2` with the current keeper
and init, the reset-patched libkrun helper and the unchanged hvi helper. Each of
the eight editor sessions reached task output in 14.4-14.6 s. The exported
binaries are byte-identical to 2026-11-14 per fixture (Nix `d44b7d87…`, Alpine
`aed8a3be…`), and cold restart reused the installed server. Evidence:
`results/{libkrun,hvi}-macos-arm64-remote-ssh-{nix,alpine}-pinned.json`. The
excluded runs are listed in the findings file: an operator-closed window, an
interrupted batch, rows run under Copilot dialogs, and rows run concurrently
by two agent sessions.

What is still not pinned:

- the VS Code application bundle, identified only by version and commit;
- `~/.vscode-shared`, the application shared storage, which lies outside the
  isolated profile;
- the complete code-server editor builder closure.

### Panic after sync acknowledgement and backend reset exits (2026-11-14)

The preserved original libkrun helper demonstrates a counterexample to the v6
predicate: PID 1 sends a real matching `SYNCED` reply, then exits after a fixed
250-ms delivery window. The kernel panics, but the helper returns zero and the
old predicate reports `orderly`. The failed baseline is retained in
`results/libkrun-macos-arm64-postack-before.json`; recovery still verifies the
existing build, 32 acknowledged Redis keys and the live sibling's identity/data.

The local [reset-exit patch](patches/libkrun-macos-reset-exit.patch) keeps macOS
ARM64 PSCI `SYSTEM_RESET` distinct from `SYSTEM_OFF` through HVF and the vCPU
exit response. Reset follows the nonzero error path; poweroff retains zero. This
is an experimental integrator patch, not an upstream fix or Linux/x86-64 claim.
The helper embeds its patch hash and advertises the narrow PSCI semantics.
`build_helper.py` checks both patches and the complete effective diff. An older
single-patch source artifact is refused: retain it separately, then prepare a
fresh artifact with `--from <retained-checkout>`. The earlier executable and
source tree remain retained for the counterexample.

`StopReceipt` now defaults to refusing an orderly classification for ambiguous
zero exits: intent plus a matching acknowledgement yields `unverified-stop`
until the trusted caller explicitly supplies backend exit qualification. The
native probe requires libkrun's reviewed reset patch provenance, or the exact
previously reviewed hvi helper hash/provenance. It also checks the executable
hash before every new helper incarnation and at the end. hvi's wrapper already
accepts only `Stop::SystemOff`; its binary is unchanged.

The final seven-case set passes on each adapter across sixteen fresh boots,
including the post-ack panic. All three panic cases return one and classify as
crashes; two confirmed poweroffs return zero, and explicit host force remains
distinct. The earlier protocol refusal controls, existing build/32-key recovery
and sibling survival also pass. All 77 Python tests pass. Evidence:
`results/{libkrun,hvi}-macos-arm64-postack.json` and
`results/macos-arm64-postack-validation.json`. These runs use fresh ordinary and
compile-time fault fixtures (`pid1_exit_probe_schema=2`); the ordinary sibling
refuses the new `TEST PID1 ARM POSTACK` command.

The baseline uses `--post-ack-only --helper <preserved-helper>`. The final
`stop_probe.py` invocation runs all seven cases by default. `--discard-private`
removes only that run's private disks/controller directories after owned helper
and endpoint cleanup; raw reports, exports, console/identity evidence and intent
records remain. An initial calibration rebuilt the helper path during execution;
it was interrupted, marked invalid and excluded before the immutable baseline.

The proof covers a fixed post-ack panic window in a cooperative fixture. A guest
can lie about sync or deliberately power off; this is not attestation, complete
service shutdown/unmount, supervisor replay, host power-loss durability or
arbitrary failure-timing coverage. Earlier Remote-SSH, density, preparation and
CLI/TLS results stay bound to their own helper/guest hashes. Assessment v8
retains those results and the production no-go.

### Keeper frame schemas and connection phases (2026-11-14)

`protocol_probe.py` exercises the real common keeper parser through the fixed
Unix/vsock mapping on two ordinary minimal guests. The preserved libkrun
baseline fails 11 of 22 refusal conditions: unknown tags and nonempty `Query`
headers wait for bodies, unknown instance/session/boot selectors are ignored,
and unexpected frames on an established session are ignored or interpreted as
stdin EOF. Four forged-selector requests execute their ordinary command in the
addressed VM; console records show none executing in the sibling. This is a
message-validation counterexample, not an observed cross-VM escape.

The shared `src/keeper/protocol.rs` now refuses invalid tags and nonzero payload
lengths for `Query`/`StdinClosed` before body allocation/read. Structured requests
and responses reject unknown fields, including nested PTY/session records.
Canonical wire shapes and the existing 16-MiB frame cap remain. In
`src/keeper/connection.rs`, an unexpected frame after `Spawn` ends that
connection through the existing TERM/grace/KILL cleanup path. Signal and resize
remain tied to the owning connection; no wire field selects another session.

Both native macOS ARM64 adapters pass all 24 final cases across six fresh boots:
18 initial-message checks, four established-session checks and two refusal
checks after one VM cold restarts. Every case checks that existing cat sessions
in the same VM and the sibling remain live and echo exactly. Additional controls
echo 16 KiB of binary input per VM, terminate a deliberately selected session
with a valid signal, and verify the sibling helper's native creation identity
survives the restart. All owned helpers/endpoints and new private directories
are cleaned up. The baseline's two boots are counted separately.

Five new Rust regression tests fail before the correction. Afterwards the reused
keeper/SSH crate passes 41 tests with one pre-existing ignored OpenSSH diagnostic;
all 77 Python tests, Clippy and formatting checks pass. Run:

```sh
rtk proxy python3 experiments/microvm/protocol_probe.py --adapter libkrun \
  --guest experiments/microvm/artifacts/stage-b-protocol-final/guest.json \
  --out <new-run>
```

Evidence: `results/{libkrun,hvi}-macos-arm64-keeper-protocol.json`, the failed
`results/libkrun-macos-arm64-keeper-protocol-before.json`, and
`results/macos-arm64-keeper-protocol-validation.json`. This is a fixed malformed
message sample, not host VMM/vsock parser fuzzing, an authorization protocol,
general replay prevention or denial-of-service qualification. Valid incomplete
frames, concurrency, aggregate memory and read deadlines remain separate gaps.
This row does not qualify the broader egress/shared-cache checks, full project
policy, other platforms or production VM adoption. Earlier performance, workload,
stop and Remote-SSH results keep their own keeper hashes in assessment v9.

### Layered IPv4 egress and copied-cache checks (2026-11-15)

`build_boundary_guest.py` reuses the exact v9 keeper binary and checks its source
receipt, then builds an ordinary Alpine workload guest and a separate opt-in
diagnostic guest. A static C probe runs as a real keeper child. Each adapter's
runner makes a byte-verified private copy of the existing Alpine toolchain
image; privileged write attempts never target the original measured image.

Both native macOS ARM64 adapters pass 65 final checks across six total boots:
three 20-check child samples per adapter (both VMs, then one after cold restart),
two host profile checks, one ordinary-guest refusal and two privileged raw-device
observations. Live same-VM/sibling canaries echo after every phase, the sibling's
native helper identity remains unchanged, and the already uploaded probe
persists without rebuilding. Source and copied cache hashes stay unchanged.
Helpers/endpoints, private runtime/controller directories and verified successful
cache copies are removed; raw logs and input receipts remain.

The reported enforcement layers are deliberately distinct:

- TCP connect to a live unlisted loopback port, an unlisted external port and an
  unlisted bind return `EACCES`. Allowed loopback HTTP identifies the correct VM;
  allowed TCP bind and private file operations work.
- On an allowed TCP port, a fixed TEST-NET IPv4 destination has no route. An
  external UDP send also returns `ENETUNREACH`. The interface inventory contains
  only `lo`; NIC/TSI remain absent.
- UDP delivery on an unlisted loopback port **works**. This is not UDP filtering
  by Landlock. IPv6 socket creation returns `EAFNOSUPPORT` because the pinned
  kernel has IPv6 compiled out; IPv6 is not qualified.
- Guest cache append/truncate/create/unlink/rename/hardlink and write-through-
  workspace-symlink attempts return `EROFS` in these samples. Raw cache/private/
  bootstrap device reads through keeper children return `EACCES`. The host
  helper profile also refuses protected cache/checkout reads, writes and a live
  controller Unix socket with functioning controls.

The test-only PID 1 fixture makes a fixed raw-cache attempt before mounting data
disks or starting keeper; the ordinary guest refuses `TEST CACHE WRITE`. A
private unmounted state-disk sector supplies a write/read/restore positive
control, disjoint from the boot counter and test SSH bootstrap. Although
`BLKROSET` returns zero, `BLKROGET` stays one and the cache write returns `EPERM`.
The reported layer is therefore **guest block read-only**, not a demonstrated
VMM-backend bypass. An earlier mounted-device calibration and the unsuccessful
strict bypass precondition are retained separately, never counted as final
qualification. Likewise, the older startup `ro=1` check alone does not show that
the guest read-only flag was cleared; host descriptor/profile evidence is a
separate proof.

All 84 Python tests pass. Both C fixtures and the child probe build with
`-Wall -Wextra -Werror`; root formatting and OpenSpec checks pass. No Rust keeper
source or VMM binary changed in this follow-up. Run:

```sh
rtk proxy python3 experiments/microvm/build_boundary_guest.py --out <new-fixture-directory>
rtk proxy python3 experiments/microvm/boundary_probe.py --adapter libkrun \
  --fixtures <fixture-directory> --out <new-run>
```

Evidence: `results/{libkrun,hvi}-macos-arm64-egress-cache.json` and
`results/macos-arm64-egress-cache-validation.json`, with both failed calibrations
retained. This fixed Alpine sample does not qualify arbitrary malicious virtqueue
writes, a UDP/IPv6 firewall, guest-root attestation, Nix/fleet cache namespaces,
host parser fuzzing, hostile preparation or other platform rows. Performance,
storage and earlier workload/editor/stop results keep their original artifacts
in assessment v10; production adoption remains no-go.

### Keeper admission, frame deadlines and stop quiescence (2026-11-20)

The v9 keeper accepted any number of connections and waited indefinitely for a
frame to complete. On the v9 minimal guest, both native adapters fail all 12
new cases: oversized control headers, an idle connection, truncated headers and
bodies held open, a byte-by-byte Spawn, incomplete frames inside a session, 20
stalled connections, and two PID 1 control stalls. Nothing closes within the
probe's window. The v8 stop receipt has a separate gap. With Redis running and a
writer that ignores TERM holding the workspace, it classifies the stop as
`orderly`. On the host, though, the workspace superblock is still mounted and
has a journal to recover (`incompat_recover`). Both counterexamples are retained
on both adapters.

Changes in the shared `src/keeper/`:

- **Deadline.** A new connection gets 1 s to complete its first `Spawn`/`Query`.
  Inside a session, a frame must complete within 1 s of its first byte. Idle
  sessions are not timed out.
- **Per-tag caps.** Stdin/stdout/stderr and `QueryResult` keep 16 MiB. `Spawn`
  gets 4 MiB, above `ARG_MAX` on macOS and Linux, so no command the kernel would
  accept is refused. Other control frames are capped at 64 KiB. Buffers grow
  only as bytes arrive.
- **Admission.** At most 16 simultaneous connections. The 17th receives
  `SpawnErr` immediately, at accept.

The guest caps its relays at 24. PID 1 bounds each control connection to 1 s
and 512 commands. Before acknowledging a stop, PID 1 sends TERM, then KILL, to
every child, then unmounts the workspace and toolchain. If an unmount fails, it
answers `ERR shutdown-busy` and does not acknowledge.

Both native macOS ARM64 adapters pass:

- the protocol probe, 38 cases including the 12 new ones, with continuous
  canaries and one cold restart (three boots per adapter);
- all seven stop cases (eight boots per adapter).

On the trickle Spawn, the host sees the close about 0.11 s after the keeper's
deadline. Of the 20 stalled connections, 13 are evicted at the deadline and 7
are refused at admission. A fresh `Spawn` then works while the client still
holds all 20 descriptors open. The final stop leaves the workspace superblock
clean, and the build plus 32 acknowledged Redis keys are recovered afterwards.

Three harness defects and one real regression came up along the way. They are
recorded as excluded runs in the validation:

- **Send-based refusal checks.** On macOS, a send to a Unix socket whose peer
  shut its read side blocks instead of returning EPIPE (measured). The probe now
  observes refusals by reading.
- **Recovery `Spawn`.** It passed `/bin/sh` as the script.
- **Console line ending.** The quiescence marker was matched with LF, but the
  console tty writes CRLF.
- **Relay shutdown (real regression).** libkrun repeats the guest's shutdown
  flags on its host socket. On macOS, `shutdown(RDWR)` fails with ENOTCONN once
  the client has half-closed, so two half-close cases saw no EOF until the 5 s
  proxy reaper ran (measured). The relay again shuts down Write, then Read.

The first libkrun baseline used the faulty harness. It was rerun on the same v9
guest and fails the same 12 cases. The hvi baselines are new.

The first version of the Rust test for the in-session deadline wrote the header with
its bytes in the wrong order. It passed through the invalid-tag path and never
reached the deadline it was named for. It now uses a valid stdin header and
checks that the session ends no earlier than the deadline. Tests:

- main crate: 30 keeper tests;
- `guest-keeper`: 45 tests, one ignored;
- 86 Python tests;
- Clippy and formatting checks.

Run:

```sh
rtk proxy python3 experiments/microvm/build_keeper_guest.py --out experiments/microvm/artifacts/stage-b-protocol-admission
rtk proxy python3 experiments/microvm/build_keeper_guest.py --nix --out experiments/microvm/artifacts/stage-b-nix-quiescence-control
rtk proxy python3 experiments/microvm/build_keeper_guest.py --nix --pid1-exit-probe --out experiments/microvm/artifacts/stage-b-nix-quiescence-exit
rtk proxy python3 experiments/microvm/protocol_probe.py --adapter libkrun \
  --guest experiments/microvm/artifacts/stage-b-protocol-admission/guest.json --out <new-run>
rtk proxy python3 experiments/microvm/stop_probe.py --adapter libkrun \
  --guest experiments/microvm/artifacts/stage-b-nix-quiescence-exit/guest.json \
  --control-guest experiments/microvm/artifacts/stage-b-nix-quiescence-control/guest.json \
  --out <new-run> --discard-private
```

Evidence:

- `results/{libkrun,hvi}-macos-arm64-keeper-admission{,-before}.json`;
- `results/{libkrun,hvi}-macos-arm64-stop-quiescence{,-before}.json`;
- `results/macos-arm64-keeper-admission-quiescence-validation.json`.

This is a fixed sample, not a denial-of-service qualification. Any peer that can
reach the socket can still occupy all 16 slots for up to 1 s at a time.
Companion services, a process in uninterruptible sleep and host power loss are
not covered. Earlier measurements keep their original keeper/guest hashes.
Production adoption remains no-go.

### Session output backpressure and a libkrun vsock stall (2026-11-20)

The keeper sent each session's output through an unbounded channel. A client
that kept its connection open but stopped reading (a suspended `devcroft exec`,
or any peer on the socket) did not slow the child down: the keeper read
everything and held it in memory. The channel is now bounded at 32 frames of at
most 8 KiB, so the child blocks on its pipe or pty once 256 KiB are queued. This
is shared keeper code, so the process tier gets the same fix. A unit test in
`src/keeper/connection.rs` fails on the old channel and passes on the new one.

The native case, `unread-output-backpressure`, starts a session that writes
64 MiB, reads nothing for 2 s, and meanwhile:

- asks the same VM, over a new connection, whether the child has finished;
- echoes through the sibling VM's canary;
- then drains everything and checks every byte arrived.

The guest's policy grants no `/dev/zero` and its busybox has no
`yes`/`truncate`/`dd`, so the case writes with shell builtins.

On the old guest the child finishes while nobody reads, on both adapters. With
the bounded channel, hvi passes all 39 protocol cases. libkrun still failed this
one, and the failure was in the VMM rather than the keeper. **One unread host
client stalled every vsock connection of that VM:** other keeper sessions, SSH
and the editor. A new connection to the same VM got `SpawnOk` only when the
unread client resumed reading, 3.0 s later. The sibling VM was unaffected.

The cause is in libkrun's unix proxy. It writes guest data to its host socket
with a blocking `send` on the vsock queue thread, and it returns credit to the
guest as soon as the bytes reach the kernel buffer, not when the client reads
them. Once the buffer is full, that thread blocks for the whole device. Adding
`MSG_DONTWAIT` was not enough: on macOS it does not make `send` non-blocking on
a blocking `AF_UNIX` socket (measured), so the first version of the patch still
blocked.

The local patch makes four changes:

- connected proxies stay `O_NONBLOCK`;
- data the host socket cannot take is queued per connection and flushed when the
  socket becomes writable;
- credit advances only as bytes reach the socket, so the queue is bounded by the
  advertised 8 MiB, and a guest that exceeds its credit is reset;
- a guest shutdown or close waits until its queue drains.

`build_helper.py` now checks the series by applying it in order to a throwaway
index, because this patch touches files the half-close patch also touches. A
draft upstream report, not filed, is in `docs/libkrun-vsock-backpressure-issue.md`.

With the patch, libkrun passes all 39 protocol cases with one cold restart. The
new connection is served in 1 ms while the client is not reading. All seven stop
cases and the OpenSSH/SFTP/forwarding smoke pass too.

```sh
rtk proxy python3 experiments/microvm/build_helper.py
rtk proxy python3 experiments/microvm/build_keeper_guest.py --out experiments/microvm/artifacts/stage-b-protocol-backpressure
rtk proxy python3 experiments/microvm/protocol_probe.py --adapter libkrun \
  --guest experiments/microvm/artifacts/stage-b-protocol-backpressure/guest.json --out <new-run>
rtk proxy python3 experiments/microvm/protocol_probe.py --adapter hvi --backpressure-only \
  --guest experiments/microvm/artifacts/stage-b-protocol-admission/guest.json --out <new-run>
```

Evidence:

- `results/{libkrun,hvi}-macos-arm64-keeper-backpressure{,-before}.json`;
- `results/libkrun-macos-arm64-keeper-backpressure-unpatched-vmm.json`;
- `results/libkrun-macos-arm64-{stop,ssh}-vsock-backpressure-patch.json`;
- `results/macos-arm64-keeper-backpressure-validation.json`.

Limits:

- One 64 MiB sample per row, with no throughput comparison.
- libkrun's queue is bounded per connection, not per VM: up to 8 MiB each.
- The Linux rows have not run.
- Earlier libkrun density, preparation, workload, Remote-SSH and agent rows used
  the unpatched helper.
- At the time of these runs, the `devcroft exec` client queued stdin in an
  unbounded channel. It has since been bounded, together with the keeper's
  child-stdin writes; see `docs/implementation-log.md` (2026-11-20).

Production adoption remains no-go.

### Host vsock fuzzing, hardening, and hardened density rerun (2026-11-23 - 2026-11-25)

Device-level fuzzing of both pinned, patched host vsock implementations (`fuzz/`, no VM booted) exposed three issues in `libkrun` (`krun-acceptor-unreachable`, `krun-tx-chain-amplification`, and `krun-rw-before-response`) and an unbounded host-to-guest pending reply queue in `hvi` (`hvi-pending-unbounded`, 200,001 entries across 200,000 packets without RX buffers).

- **`libkrun` hardening (`3.6.4.2`):** Adopted `patches/libkrun-vsock-hardening.patch` (listening proxies ignore data operations, TX copy is bounded by declared header length, and accepted host sockets stay non-blocking). All 108 `devices` library tests, 22 helper unit tests, and all five ordinary native VM rows (`stage-a`, `keeper`, `ssh`, `protocol`, `stop`) pass with helper `59d009804d6c...`, plus Nix workload, Nix Chrome editor, and Codex/Claude agent start (`<= 1.20 s` / `<= 1.52 s`). Note that the adopted patch drops connections on failed `fcntl` whereas the fuzzed candidate ignored it (35 of 2,930 random rounds failed the final check), and device-level probes were not rerun on that final diff.
- **`hvi` pending bound (`3.6.4.3`):** Adopted `patches/hvi-vsock-pending-bound.patch` (`TX_PENDING_WATERMARK = 256` with `RX_QUEUE` resumption). All 563 `hvi` library unit tests (6 ignored), device-level `fuzz_pending_growth` (`pending = 256` across 200,000 packets without RX buffers), 7.949 M random actions (0 panics / 0 unhealthy), and all five ordinary native VM rows pass with helper `0187e0af...` (`stop_probe.py` updated to verify provenance against `fixtures/upstream.json`).
- **Matched hardened density rerun:** The matched 180-case native density comparison passes across both hardened helpers (`libkrun`: max 383.36 MiB post-build idle, 2.046 GiB standalone storage, 4.0–5.6 MiB 8-VM controlled recovery residual per environment; `hvi`: max 401.41 MiB, 2.041 GiB, 180.5–181.0 MiB residual).

Evidence: `results/macos-arm64-vsock-fuzz.json`, `results/macos-arm64-vsock-hardening.json`, `results/macos-arm64-hvi-pending-bound.json`, `results/macos-arm64-vsock-hardening-workloads.json`, `results/macos-arm64-density-vsock-hardened.json`, and `results/macos-arm64-evaluation-assessment-v15.json`. Device-level fuzzing only (no booted-VM trigger reproduction, coverage-guided fuzzing, TSI paths, or double-fetch), Linux and x86-64 rows remain not-run, and production adoption remains no-go.
