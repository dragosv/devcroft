## Context

The keeper starts from an empty environment (`env_clear` in
`src/lifecycle/up.rs`, `own-sandbox-environment`). Its variables are
`KeeperEnv::vars`: the provider's resolved environment, then devcroft's own.
`[env] vars` and `[env] forward` are applied after provider resolution
(`add-mvp-core` config, "Static environment variables"). `exec` and `shell`
send no client environment. The SSH server accepts `TERM`, `LANG` and `LC_*`
from a client's `env` request (`src/ssh/server.rs`, `env_allowed`).

So today a session's locale comes from, in order:

1. the provider;
2. the manifest;
3. for SSH only, the client.

It is unset when none of them sets it. Nothing checks the value.

What a locale name needs in order to load depends on the C library that loads
it:

- **macOS:** every program links the host's `libSystem`. Its `setlocale` reads
  `/usr/share/locale/<name>/LC_*` and honors `PATH_LOCALE`. `C.UTF-8` is a
  directory there.
  - Measured on 2026-12-13 on macOS 15.8.3, with conda-forge Python 3.12 and
    `/usr/bin/perl`:
    - `setlocale("C.UTF-8")` succeeds on the host;
    - in a sandbox, a named locale loads only with the `brew:system-data`
      grant;
    - `LANG=xx_YY.UTF-8 perl -e 1` prints `perl: warning: Setting locale
      failed`, and `LANG=C.UTF-8` prints nothing.
- **Linux, glibc:** `C.UTF-8` is built in from glibc 2.35. Any other name
  needs a compiled locale in `LOCALE_ARCHIVE`, in `LOCPATH`, or in the glibc's
  compiled-in default archive. Nix closures commonly set `LOCALE_ARCHIVE`
  through the provider. conda and pixi environments use the host's glibc.
- **Linux, musl:** `setlocale` accepts any name. Character handling is always
  UTF-8.

## Goals / Non-Goals

**Goals:**

- Every session gets a UTF-8 locale by default, the same on every host, with
  no language-specific rules.
- A locale the manifest names is checked at `up`, so a value the environment
  can't load is a configuration error, not a warning on every perl start.
- The host's locale arrives only through an explicit `[env] forward`.
- The chosen value and its source are inspectable.

**Non-Goals:**

- Shipping devcroft's own locale data. The tables are in a format private to
  the C library that reads them: Apple's `RuneMagB` on macOS, and the glibc
  version's own on Linux. A copy would go stale against the library.
- Generating locales (`localedef`) for a closure that lacks one.
- A per-session locale. The locale is resolved once at `up`, like the rest of
  the environment.
- Choosing a language for the user. The default is `C.UTF-8`, never
  `en_US.UTF-8`.

## Decisions

### D1. Default `LANG=C.UTF-8`, applied only when nothing else set a locale

The default applies when the resolved environment, meaning the provider's
plus `[env] vars` and `[env] forward`, sets neither `LANG` nor `LC_ALL`. It
sets `LANG` only, so a program or user can still narrow one category with
`LC_*`. An `LC_*` category the manifest sets without `LANG` keeps the default
`LANG` beneath it.

*Alternative:* `en_US.UTF-8`. Rejected: it imposes English language rules,
it needs a compiled locale on Linux closures that don't ship one, and its
collation differs between macOS versions.

*Alternative:* inherit the host's `LANG`. Rejected: the sandbox's
environment would depend on the shell that ran `up`, which is what
`own-sandbox-environment` removed.

### D2. Precedence and what is checked

From lowest to highest precedence:

1. the default;
2. the provider;
3. `[env] vars` or `[env] forward`. A name can't be in both; config already
   refuses that.

Which values are checked:

- **Values the manifest supplies** (`vars` or `forward`) are checked. A value
  that doesn't load fails `up` at layer `config` with exit 2, naming the
  variable, the value, its source (`manifest:env.vars.LANG`, or
  `manifest:env.forward` with "the host's value"), and the reason.
- **Values the provider supplies** are not checked. They are the locked
  environment's own, and the provider may carry its own `LOCALE_ARCHIVE`.
  Checking them would make a working closure fail on a check devcroft can get
  wrong.
- **The default** is checked. If it doesn't load, `LANG` stays unset and `up`
  prints one warning (D5).

`C` and `POSIX` always load and need no check.

### D3. "Loads" means: the session's C library would accept it

The check runs at `up`, host-side, before the keeper starts. It inspects files
and runs nothing of the project's.

- **macOS:** `<name>` loads when `/usr/share/locale/<name>/LC_CTYPE` exists.
  The directory is granted to the sandbox (D4), so what `up` sees is what a
  session sees. Names are compared exactly, as `libSystem` does.
- **Linux:** the check finds the C library the environment's programs load
  by reading the `PT_INTERP` of ELF executables in the `PATH` entries the
  provider added, and collecting the distinct interpreters.
  - **glibc** is identified by the `libc.so.6` beside its interpreter. Its
    version comes from the `GNU C Library ... version X.Y` string in that
    file, read and never executed.
    - `C.UTF-8` loads from 2.35 on.
    - Any other name loads when the session's `LOCALE_ARCHIVE`, or the
      glibc's default archive, contains it, or when `LOCPATH/<name>`
      exists. The archive's name table is parsed per glibc's
      `locarchive.h`.
  - **musl** accepts every name.
  - When the environment has several glibcs, a value must load in each of
    them.
  - When none can be identified, for example because no dynamically linked
    program is on the provider's `PATH`, the default isn't applied (one
    warning), and a manifest value is accepted with that same warning,
    because devcroft can't prove it wrong.

The Linux half is designed but not measured. Task group 4 measures it on a
Linux host before it ships, and may revise it.

### D4. macOS grants `/usr/share/locale` to every sandbox, with origin `env:locale`

A default that applies to every session needs its tables in every sandbox.
The grant is read-only and carries a new origin, `env:locale`, so `policy
--render` and `why` attribute it.

- It replaces `brew:system-data`, which would only duplicate it, and that
  origin is removed.
- The `locale` name stays in the agent recipe `system_data` list. It is
  harmless, and a recipe digest that names it stays valid.
- The directory is public operating-system data, read-only under SIP, and
  its symlinks stay inside it (measured 2026-12-13).
- It is host data, so collation follows the host's macOS version. This is
  the same footing as `libSystem` itself, which the `artifact` guarantee
  already names as the host's.

Linux needs no grant change. The archive or `LOCPATH` the check reads is
already in the environment's grants, because the provider's closure supplies
it. A host glibc's archive under `/usr/lib/locale` is examined in task 4.3.

### D5. The fallback warning

When the default can't load, `up` prints exactly one line:

```text
devcroft: warning: session locale: C.UTF-8 doesn't load in this environment (<reason>); sessions start with LANG unset, the C locale. Set [env] vars LANG to a locale the environment provides.
```

Possible values of `<reason>`:

- `glibc 2.31 has no built-in C.UTF-8 and the environment carries no locale archive that defines it`;
- `no dynamically linked program on the environment's PATH identifies its C library`.

The reason is recorded in `Meta` (D7), so `status` repeats it without
recomputing.

### D6. SSH stops taking the client's locale

`env_allowed` keeps `TERM` and drops `LANG` and `LC_*`.

- OpenSSH on macOS sends `SendEnv LANG LC_*` by default. A host `LANG`
  overriding a checked project locale per connection reintroduces both
  problems this change removes: host-dependent environments, and unloadable
  values that print warnings.
- Refusing an `env` request is silent to OpenSSH clients, which treat it as
  advisory.
- A user who wants the host's value declares `[env] forward = ["LANG"]`,
  which is checked.

This amends `add-mvp-core`'s "SSH feature coverage for editors" requirement
(task 1.4).

### D7. Recorded and shown

`Meta` gains `session_locale: Option<SessionLocale>`, holding:

- the value, or none;
- the source: `default`, `manifest:env.vars.<VAR>`, `manifest:env.forward`
  or `provider:<name>`;
- the fallback reason, if any.

Where it shows:

- `status` prints `locale: C.UTF-8 (default)` or `locale: none (<reason>)`.
- `doctor` prints the same line with the remedy.
- Fleet agents (`src/fleet/supervisor.rs`) resolve the locale the same way
  from their own manifest.

An absent field in an older `Meta` reads as "not recorded". It never reads
as `none`, because nothing was checked.

## Risks / Trade-offs

- **The Linux library detection can be wrong.** A closure whose `PATH`
  programs are static, or that mixes C libraries, yields no or several
  answers.
  - Mitigation: an unidentified library never fails `up`. It costs only the
    default, with one warning.
  - A manifest value is accepted, with the warning, when the check can't
    decide.
- **BREAKING for SSH users who relied on their client's `LANG`.** After
  this change they get `C.UTF-8`, or the project's value. The remedy is
  `[env] forward = ["LANG"]`, documented in `docs/known-gaps.md`.
- **A project starts failing at `up`** if its manifest already names a
  locale its environment can't load. That project had broken locale behavior
  already, so the failure names it.
- **Every macOS sandbox gains a read grant.** It is public, read-only,
  version-coupled operating-system data, attributed with its own origin. This
  reverses the "only where a consumer asks" scoping of `brew:system-data`,
  because the consumer is now every session.
- **`C.UTF-8` sorts by code point.** Users who want language collation set
  `LANG` themselves. That is the point of the override.

## Migration Plan

Existing sandboxes pick the locale up at their next `up --recreate`. `Meta`
without the field shows as "not recorded" until then. Rollback removes the
`env:locale` grant and the default. It restores the SSH allowlist only if
the amendment to `add-mvp-core` is reverted with it.

## Open Questions

- Should a manifest value that devcroft can't check on Linux (D3, no
  identifiable library) be accepted, as designed, or refused? Accepting it
  keeps working closures working. Refusing it is stricter than the evidence.
