# Change: add-session-locale

## Why

A session starts with no `LANG`, so every program runs in the `C` locale,
which is ASCII. Python (3.7 and later) and Node don't mind. Other programs do:

- tmux draws its borders in ASCII;
- `less`, `man` and `git log` print non-ASCII text as escapes;
- bash's readline mis-edits multibyte input;
- `sort` and `grep` character classes ignore anything outside ASCII;
- perl and psql fall back to byte semantics.

The keeper's environment starts from nothing (`own-sandbox-environment`), so a
locale arrives only when one of these sets it:

- the provider;
- the manifest's `[env] vars`;
- `[env] forward`;
- an SSH client's `env` request.

Nothing checks the value. A `LANG` that names a locale the environment can't
load is worse than none. perl prints `Setting locale failed` on every start,
and bash prints `cannot change locale`. A macOS OpenSSH client sends the
host's `LANG` by default (`SendEnv LANG LC_*`), and a Linux sandbox's glibc
may not define that locale.

On macOS the locale tables in `/usr/share/locale` are readable only in a
sandbox with a brew prefix (`brew:system-data`) or an agent recipe that names
`system_data = ["locale"]`. Even `C.UTF-8` doesn't load anywhere else.

## What Changes

- **A fixed default, `LANG=C.UTF-8`, resolved once at `up`.**
  - When neither the provider nor the manifest sets `LANG` or `LC_ALL`, every
    session, hook and service gets `LANG=C.UTF-8`, provided the environment
    can load it. It's identical on every host. It gives UTF-8 character
    handling with byte-order collation, with no language rules.
  - When `C.UTF-8` can't be loaded, `LANG` stays unset. `up` succeeds with
    exactly one warning that names the reason and the fallback.
- **The manifest overrides it with the keys it already has, and `up` checks
  them.**
  - A locale value in `[env] vars` or `[env] forward` (`LANG`, `LC_ALL`,
    `LC_CTYPE` and the other `LC_*` categories) replaces the default.
  - `up` checks that each such value loads, and fails at layer `config` (exit
    2) naming the variable, the value and where it came from. A forwarded
    value is named as the host's.
  - No new manifest key: `[env] vars = { LANG = "en_US.UTF-8" }` is the
    override.
- **The host's locale never arrives unless the manifest declares it.**
  - **BREAKING:** the SSH server stops accepting `LANG` and `LC_*` from the
    client's `env` request and keeps `TERM`. This amends `add-mvp-core`'s
    "SSH feature coverage for editors" allowlist.
  - `[env] forward = ["LANG"]` stays the one declared way to take the host's
    value, and it is checked like any other value.
- **macOS: the locale tables become a grant of the session locale.**
  - Every macOS sandbox gets `/usr/share/locale` read-only, with a new origin,
    `env:locale`, shown in `policy --render` and `why`.
  - `brew:system-data` is removed as redundant.
  - The agent recipe name `locale` stays in the closed `system_data` list.
- **Inspectable.** The resolved locale and its source (`default`,
  `manifest:env.vars.LANG`, `manifest:env.forward`, `provider:<name>`, or
  `none` with the reason) are recorded in `Meta` and shown by `status` and
  `doctor`.

## Capabilities

### New Capabilities

- `session-locale`: the default session locale, its precedence against the
  provider and manifest, the load check at `up`, the one-warning fallback,
  and the exclusion of the host's locale.

### Modified Capabilities

- `policy`: a read-only `/usr/share/locale` grant on macOS, with origin
  `env:locale`, which replaces `brew:system-data`.

`add-mvp-core`'s `ssh` requirement "SSH feature coverage for editors" is
amended by an explicit task here, as AGENTS.md prescribes for a requirement
owned by another active change.

## Impact

- **Code:**
  - `src/lifecycle/up.rs`: resolution and the check at `up`; `KeeperEnv`
    carries the value.
  - `src/fleet/supervisor.rs`: the same for fleet agents.
  - `src/ssh/server.rs`: the `env` allowlist.
  - `src/policy/mod.rs`: the `env:locale` origin and grant; `brew:system-data`
    is removed.
  - `src/lifecycle/state.rs`: `Meta`.
  - `status` and `doctor`.
- **Docs:**
  - `docs/invariants.md`: the origin table.
  - `docs/known-gaps.md`: the locale section.
  - `add-brew-package-layer` design D5 and task 6.6.
- **Behavior:**
  - Sessions that had no `LANG` get `C.UTF-8`.
  - A project whose manifest names a locale its environment can't load stops
    starting, with the reason.
  - An SSH client's `LANG` is ignored.
- **Platforms:** macOS is designed and measurable now. Linux depends on the
  environment's C library and needs a Linux host to measure (design D3).
