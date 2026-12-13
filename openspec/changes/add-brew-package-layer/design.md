## Context

A sandbox's environment is resolved once, at `up`, from a qualified provider.
Adding a tool means editing the project's declarative environment and
recreating the sandbox. Homebrew is rejected as a provider in
`docs/decisions.md`, because it can't reproduce a project environment, and
that holds. What's missing is a cheap, familiar way for the person or agent in
a session to add a CLI tool for themselves.

**zerobrew** (`zb_io`, `zb_core`; MIT/Apache-2.0) is a Rust reimplementation
of Homebrew's bottle installer. It reads the `formulae.brew.sh` API, downloads
bottles from `ghcr.io`, relocates them into a chosen prefix, links them, and
runs a small set of post-install steps. HEAD `52094783`, from 2026-12-03, is
the revision measured here.

**Measured on 2026-12-11** (macOS 15.8.3, arm64, provider pixi):

- **Signer spike (`spikes/zerobrew-signer`).** zerobrew calls
  `codesign --sign - --force --preserve-metadata=…` from `PATH` for every
  Mach-O it changes, and `sw_vers -productVersion` to pick a bottle tag.
  - A multi-call applet that recomputes the CodeDirectory code-slot hashes
    installed `jq` and `oniguruma`. It re-signed three files, `codesign -v`
    accepted them, and `jq` ran.
  - `install_name_tool`, `otool` and `cc` weren't called: with a 12-character
    prefix, every rewrite fit in place.
  - With a signer that fails, signs nothing or is missing, zerobrew reported
    `installed=2` with no error. Its `warn!` reaches no one without a
    `tracing` subscriber. The kernel then killed the binaries (exit 137).
    Only the driver's own check caught all three files.
- **Grant (`research-brew`, commit `b469932`).** `/opt/zb/<id>` is granted
  read-write with origin `brew:prefix`.
  - An install run from inside sandbox B, through the egress proxy with three
    hosts allowed, succeeded, and `jq` ran in B.
  - B couldn't exec, list or write A's prefix. `/opt/zb` itself wasn't
    listable. A request to a host the manifest didn't allow failed.
  - A link from `/opt/zb/<id>` into the workspace is **not** enough: Seatbelt
    refuses both exec and the dyld load through the link.
- **Side findings.**
  - A Mach-O overwritten in place after it has run is killed by the kernel.
    Replace it through a copy and a rename.
  - A binary linked against the host's Homebrew `liblzma` is refused inside a
    sandbox, which is correct. Link the applet's dependencies statically.

## Goals / Non-Goals

**Goals:**
- `brew install|uninstall|list|info` in every sandbox, under every provider,
  on macOS (arm64 first) and Linux (arm64 and x86_64 as separate rows).
- No host tool, no host-side execution, and no change to the session's
  authority beyond the `brew:prefix` grant.
- A prefix whose state after any failure is predictable and checked.
- Everything the layer adds is visible in `policy --render`, `why` and
  `status`.

**Non-Goals:**
- Reproducibility. The layer is a journal, not a lock. No `Brewfile` restore
  on recreate in this change.
- Source builds, casks, taps, `brew upgrade`, `brew doctor` and services.
- Sharing a prefix or a download cache between sandboxes.
- A devcroft CLI command. `brew` is a runtime applet, and the devcroft command
  surface is unchanged.

## Decisions

### D1. A personal layer, never a provider
The prefix is the sandbox's own, mutable, and it's not part of the project
environment.
- **Not stale:** `status` doesn't report it stale and doesn't call it
  reproducible.
- **Not re-resolved:** `up` doesn't re-resolve it.
- **Wiped on recreate:** recreate deletes it.

This keeps the provider criteria in `docs/decisions.md` intact. It also means
the framing rule "there's no non-reproducible mode" changes. The new wording:
the *project* environment always comes from a qualified provider, and a
sandbox may carry one personal, non-reproducible layer that's labeled as such
everywhere it appears.

*Alternative:* a `brew` provider backed by `Brewfile.lock.json`. It's rejected
for the reasons already in `docs/decisions.md`: the lock can't restore versions.

### D2. zerobrew in-process, inside the boundary
The applet links `zb_io` and runs inside the session's boundary with the
session's authority. Nothing runs host-side, so two-phase execution and
"environment resolves once" are untouched: installing doesn't change the
captured environment, it only adds files under a `PATH` entry that exists
from `up`.

*Alternatives:*
- Shell out to a `zb` binary: that's a second artifact to qualify and pin.
- A host-side supervisor: rejected, because it reopens the two-phase
  exception that review B1 flagged.

### D3. Prefix and root
**macOS:**
- The prefix is `/opt/zb/<id>`, where `<id>` is 4 characters of `[a-z2-7]`
  from SHA-256(project root, NUL, sandbox name), so the prefix is 12
  characters.
- The prefix is a real directory, never a link, because of the Seatbelt
  measurement above.
- An owner file (`.devcroft-sandbox`) names the project root and sandbox. A
  mismatch, a non-empty directory with no owner, a symlink, a foreign owner,
  or a group- or world-writable `/opt/zb` or prefix fails `up` at layer
  `config`, naming the path.
- Without `/opt/zb`, `up` prints exactly one warning (aspect, reason,
  fallback: no `brew`) and continues.

**zerobrew root:** the database, cache and locks live at
`<prefix>/.zerobrew`, inside the same grant, so one directory holds all of
the layer's state and one deletion removes it.

**Linux (decided 2026-12-11, task 7.1; confirmed or overturned by 7.2):**
- **The prefix is `/opt/zb/<id>`, as on macOS,** granted with origin
  `brew:prefix` and bound at the same path in the mount view. No fixed
  Linuxbrew path is needed. zerobrew relocates Linux bottles itself: it
  rewrites `RPATH`, `RUNPATH` and the ELF interpreter natively, and it
  patches the build prefix in strings in place. The Linuxbrew prefix
  (`/home/linuxbrew/.linuxbrew`, 26 characters) is longer than a sandbox's
  prefix (12), so every string fits. This replaces the earlier assumption
  that Linux bottles need a fixed prefix.
- **The glibc floor of host libraries would be 2.39.** Measured on
  2026-12-11, without running anything, from the `arm64_linux` and
  `x86_64_linux` bottles of jq, oniguruma, ripgrep, git, curl, openssl@3,
  python@3.13, node, go, tmux, neovim, glibc and gcc. They require up to
  `GLIBC_2.39`, and their interpreter is `@@HOMEBREW_PREFIX@@/lib/ld.so`.
  2.39 is exactly what the qualified hosts have (Ubuntu 24.04, x86_64 and
  arm64). Debian 12 (2.36) and Ubuntu 22.04 (2.35) couldn't run the
  bottles against their own glibc.
- **So the prefix brings its own glibc.** Before the first install on
  Linux, the applet installs Homebrew's `glibc` bottle (2.39, about 14 MB
  compressed, depending on `linux-headers@6.8`). zerobrew then points every
  ELF interpreter at the prefix's loader, and `RPATH` finds the prefix's
  libc. Nothing loads the host's loader or libc. That keeps the rule that
  the standard runtime never takes a host toolchain, removes the host glibc
  floor, and means `library_grants` doesn't need the x86_64 loader.
- **Open for 7.2:** C++ bottles (node, ripgrep) need `libgcc_s` and
  `libstdc++`. The host's copies aren't in the view, and Homebrew's `gcc`
  bottle is 155 to 170 MB compressed. 7.2 measures whether zerobrew's plan
  brings a runtime for them, or whether these formulae have to be refused
  on Linux.

Until 7.2 passes, `brew` on Linux fails with a message naming the gap.

*Alternatives:*
- `/opt/zb` per user: one `uninstall` would affect every sandbox, and a
  running sandbox would see another's changes.
- The workspace: not executable through the alias.
- `synthetic.conf`: needs a reboot and still needs a writable target.

### D4. The macOS signer is private to the applet
Before calling `execute`, the applet sets its own process `PATH` to a private
directory of links to the runtime binary: `codesign` and `sw_vers`.
`install_name_tool`, `otool`, `xcrun` and `cc` are links that log and fail, so
a need for them shows up instead of silently reaching nothing. This directory
is never in the session's `PATH`. The `codesign` applet:
- **ad-hoc or linker-signed slices:** recomputes every CodeDirectory's code
  slots, writing to a temporary copy and renaming it over the original.
  Special slots are unchanged, because zerobrew never touches the blobs they
  hash.
- **certificate-signed slices** (non-empty CMS, or no `CS_ADHOC`): refuses
  them in this change. Converting to ad-hoc is a follow-up once a bottle that
  needs it is found.
- **unsigned slices:** refuses them, because adding a signature isn't an
  in-place edit.
- **fat files:** handles each slice separately.
- **layout changes:** refuses any slice whose `codeLimit` isn't the signature
  offset, or whose slot count doesn't match it.

The technique (rehash in place, as lld and Zig's linker do for ad-hoc
signatures) is recorded in `docs/prior-art.md`. The tools aren't taken.

*Alternative:* sign natively upstream in zerobrew. That's preferred long term,
but it's a third-party contribution and the owner's call.

### D5. Self-verification and rollback
zerobrew's signing failure is invisible (see Context), so the applet doesn't
trust it.
- **After `execute`,** the applet walks every keg in the plan and checks every
  Mach-O with the same parser, in check mode.
- **On failure,** under the same lock, it unlinks the plan's kegs, removes
  their records and removes the kegs, reports the first bad file with its
  reason, and exits non-zero. A binary the kernel would kill never stays on
  `PATH`.
- **Any `post_install_failures`** are treated the same way, except
  `ca-certificates`: the applet writes devcroft's trust bundle into that keg's
  `cert.pem` instead of running the step, which needs `/usr/bin/security`.
- **`configure_glibc_runtime`** (`glibc`, `glibc@2.13`, `glibc@2.17`) is a
  step zerobrew doesn't implement, so it would fail every Linux install,
  since D3 installs `glibc` first. The applet removes that one step from the
  plan and runs it after `execute`, as Homebrew's
  `install_steps/formula_actions.rb` does: it creates the keg's
  `lib/locale` and compiles `en_US.UTF-8` plus the locales named by `LANG`,
  `LC_*` and, for `glibc` itself, `HOMEBREW_LANG`, with the keg's own
  `localedef`. It also links `<prefix>/etc/localtime` and the keg's
  `share/zoneinfo` to the system's when those are readable and the links
  don't exist. The formula's other steps (`ld.so.conf`, `ldconfig`) stay
  with zerobrew. One deviation: Homebrew fails on any locale `localedef`
  refuses. The applet fails only on `en_US.UTF-8` and warns for a locale
  taken from the session's environment, which was captured from the host
  and may name a locale this glibc doesn't define. Measured from the
  formula API (2026-12-12): 8,609 active formulae, 97–98% installable by
  metadata on each platform. The three step types zerobrew lacks are
  `init_data_dir` (21 database servers), this one (3), and
  `bootstrap_cpython` (python@3.9–3.11).
- **`init_data_dir`** (postgresql@13–19, mysql, percona-server, mariadb) is
  another step zerobrew doesn't implement, and it drops the step's fields.
  The applet maps the formula to the three shapes the API uses:
  - `postgresql*`: `initdb` into `var/<formula>`;
  - `mysql*` and `percona-server*`: `mysqld --initialize-insecure` into
    `var/mysql`;
  - `mariadb*`: `mysql_install_db` into `var/mysql`.

  It runs the initializer after the install succeeds, with the session's
  `PATH`, and skips it when Homebrew's marker file is already there. A
  failure never rolls the install back: the package stays, a data directory
  the applet created is removed, and one warning gives the command. Changes
  from Homebrew: scratch in the sandbox's `TMPDIR`, never `/tmp`; no
  `--user`, since a sandbox never runs as root and `mysql_install_db` turns
  it into a `chown` the runtime lacks; on macOS, `--force` for
  `mysql_install_db`, whose host-name lookup fails in a sandbox. On macOS,
  PostgreSQL's `initdb` isn't run at all: it needs System V shared memory,
  which Seatbelt denies, and every failed attempt leaks a segment out of the
  32 macOS allows system-wide, which in the end breaks PostgreSQL on the
  host too. Measured 2026-12-13 on macOS 15.8.3: postgresql@17 17.12
  installs with that warning, and `psql-17` runs; mariadb 13.1.2 installs
  and initializes `var/mysql`. mysql's initializer and every Linux row are
  unmeasured.
- **Host locale tables (macOS):** bottles link the host's `libSystem`, whose
  `setlocale` reads `/usr/share/locale`. A sandbox with a brew prefix gets
  that directory read-only, with origin `brew:system-data`. The grant names
  `locale` from the closed list agent recipes use for `system_data`, so no
  path enters the policy from anywhere else, and a sandbox without a brew
  prefix doesn't get it. The tables are host data, so they follow the host's
  macOS version: this is part of the layer's non-reproducibility, not a
  guarantee. `LANG` isn't set for the user. Measured 2026-12-13 on macOS
  15.8.3: `en_US.UTF-8` and `ro_RO.UTF-8` take effect, and writes are
  denied. Linux gets its locales from glibc's `locale-archive` (7.4)
  instead.
- **Window:** between link and verification, unverified binaries are on
  `PATH` for a moment. Under the accident-protection threat model that's
  acceptable and documented. A separate link step would need an upstream API.

### D6. Refused and serialized operations
- **Source builds:** a plan that contains any `InstallMethod::Source` is
  refused before download, naming the formulae.
- **Lock:** `install`, `uninstall` and rollback hold one applet lock,
  `<prefix>/.zerobrew/brew.lock`, from planning to the last write. Upstream
  `uninstall` takes no lock.
- **`uninstall`:** it refuses a formula that another installed formula depends
  on, and lists the formulae that depend on it.

### D7. PATH position
A new generation's `PATH` is: the project's entries, then
`<prefix>/bin` and `<prefix>/sbin`, then the shell directory, then the runtime
directory. Putting the project first keeps the project environment
authoritative over the personal layer. The entries exist from `up`, so new
installs appear in running sessions without per-session activation.

The prefix entries are present only where the grant is. `remove-tooling-layer`'s
requirement "A new generation composes only the project's environment and
devcroft's runtime" is amended by an explicit task in this change.

**If the project environment exports its own `brew`:** `up` warns once, and the
applet stays reachable at its runtime path. devcroft doesn't shadow the
project.

### D8. Network: brew's hosts are allowed by default, with their own origin
In a sandbox that has a prefix, devcroft adds brew's hosts to the session's
domain allowlist with origin `brew:network`. The hosts are an exact list
(`formulae.brew.sh`, `ghcr.io`, and the blob host behind `ghcr.io`'s
redirect, `pkg-containers.githubusercontent.com`), measured and pinned by a
task, with no wildcard. The project can opt out with `[network] brew = false`.
A missing install fails, so `brew install` still works in a project that
denies everything else.

- **Visibility:** `policy --render` lists each host with origin
  `brew:network`. `why --host ghcr.io` names that origin, not the manifest.
- **Only with a prefix:** without `/opt/zb`, or with `brew = false`, nothing
  is added. With `brew = false`, `brew install` exits 3, says the project
  turned brew's network off, and names the key.
- **Scope:** every process in the session, including an agent, can reach these
  hosts. Scoping them to the applet isn't possible:
  - the proxy sees only the host name, and limiting it to
    `ghcr.io/v2/homebrew/` would need TLS interception, which stays off;
  - the applet runs with the session's authority, so any credential reserved
    for it would be readable by the rest of the session.
- **What it opens:** `formulae.brew.sh` and the blob host serve static files
  for download. `ghcr.io` also accepts pushes, which is a write channel, but
  it needs a GitHub token with write access to packages. Under the
  accident-protection threat model that's an accepted, documented risk
  (`docs/threat-model.md`).
- **Where the key lives:** the opt-out belongs in the manifest, because the
  network policy is the project's. The project's author knows whether the
  sandbox must stay offline.

*Alternatives:*
- No egress of its own, with the hosts listed in the manifest. That's the
  safest option, but `brew install` would fail in most projects until someone
  edits the manifest, which defeats a familiar, personal layer.
- A user-configuration field. It's rejected because it would let the user
  widen a project's network policy without the project's say.

### D9. Who installs
Every process in the session can run `brew`, including an agent. That's the
session's own authority, and blocking it isn't feasible cleanly. `status`
lists the installed formulae with their versions. When the lifecycle hook
runner launches an install, `status` records the hook as its origin; any other
install shows an unknown origin. Origin is never inferred from the writable
database or an environment variable.

### D10. Delivery
- **Now:** zerobrew is a git dependency pinned to a revision, behind
  `research-brew`, until macOS and Linux qualify.
- **At qualification:** the gate is removed.
- **Before a crates.io release** (`cargo publish` rejects git dependencies),
  one of:
  - published `zb_*` crates;
  - a vendored copy under `vendor/` with its licenses, added to the `include`
    allowlist.

  **Deferred (owner, 2026-12-12):** devcroft isn't published on crates.io
  yet, and that isn't critical. zerobrew stays a git dependency pinned to a
  revision, and the choice is made when a crates.io release is planned.
  Neither option is free: `cargo publish` refuses a path dependency without
  a published version as it refuses a git one, so a vendored copy (or a git
  submodule) would have to compile as modules of the devcroft crate itself
  (about 30,000 lines in `zb_io` and `zb_core` at the pinned revision, and
  their roughly 27 dependencies moved into devcroft's manifest).
- **MSRV:** 1.96, raised before the gate's removal (owner, 2026-12-12), so
  the feature build needs no `+1.96.0` override.

### D11. Ships in 1.0
`brew` is part of 1.0, on macOS and Linux (owner's decision, 2026-12-11).
`docs/roadmap.md` says 1.0 adds evidence, not features. This change amends
that section to name `brew` as the one feature 1.0 adds (task 2.3), and adds
it to `prepare-v1-release`'s stable surface and release gate (task 1.2).
Two consequences:
- **Qualification:** groups 6 and 7 become part of the 1.0 gate.
- **Delivery:** the D10 decision must be settled before a crates.io release,
  not before 1.0. 1.0 ships from source and release builds, where a git
  dependency is allowed (owner, 2026-12-12).

*Alternative:* a release after 1.0. Rejected by the owner: `brew` is the
familiarity 1.0 is meant to have.

## Risks / Trade-offs

- **[A bottle outside the measured formats: unsigned slice, certificate
  signature, or a slice whose layout changes]** → The signer refuses it, D5
  rolls the install back, and the error names the file. A qualification task
  measures how often this happens across a sample of homebrew-core.
- **[`install_name_tool` needed: a version fix lengthens a dylib path]** →
  The install fails visibly through the logging stub, and D5 rolls back.
  Qualification runs a full plan on the effective macOS version, with one
  formula that installs and one that's refused.
- **[zerobrew API churn]** → A pinned revision, with a qualification run
  before each bump.
- **[Every sandbox downloads separately]** → Accepted for this change. A
  shared, content-addressed blob cache is a follow-up with its own isolation
  review.
- **[`ghcr.io` is allowed by default: any OCI pull, and a push with a
  token, from any process in the session]** → Its own origin, visible in
  `policy --render` and `why --host`. An opt-out with `[network] brew = false`.
  Documented in `docs/threat-model.md`.
- **[A prefix left behind after the sandbox's state was deleted by hand]** →
  The owner file still names it. `up` refuses a mismatch, and `doctor` lists
  prefixes with no sandbox.
- **[The host crash-report hang]** (on the measuring Mac, any non-platform
  binary killed by a fatal signal stayed in `UE`) → Not caused by devcroft.
  Tests never execute a deliberately broken binary. They check signatures
  instead.

## Migration Plan

- **New generations only.** A new runtime generation carries the `brew`
  applet, so running sandboxes keep their generation until `up --recreate`.
- **Host prerequisite:** the owner creates `/opt/zb` once.
- **Rollback:** build without `research-brew`, or remove `/opt/zb`. `up` then
  grants nothing, and existing prefixes are inert files the owner can delete.

## Open Questions

- **Delivery before crates.io:** published `zb_*` crates or a vendored copy
  (D10). Deferred until a crates.io release is planned.
- **Linux prefix:** the path and glibc floor, and whether x86_64 needs a new
  loader grant (D3).
- **Post-install failures other than `ca-certificates`:** roll back or keep as
  "incomplete". D5 chooses rollback; revisit if a common formula fails its
  post-install harmlessly. **Kept for now (owner, 2026-12-11):** in the 6.2
  sample only postgresql@17 failed this way (zerobrew doesn't support
  `init_data_dir`), and it isn't needed yet, so it stays refused.
