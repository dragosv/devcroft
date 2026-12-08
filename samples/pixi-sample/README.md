# Locked pixi environment with a native extension

A Conda-only pixi workspace: Python 3.12 and numpy from conda-forge, locked
for **macOS ARM64** and **Linux glibc ARM64**. Those are the only qualified
runtimes; x64 and musl hosts are refused. Install pixi **0.84.2 or later** on
the host. A newer release draws a warning until it is qualified.

```sh
devcroft up
devcroft exec -- python check.py
devcroft policy --render
devcroft status
devcroft rm --yes
```

`up` and `status` print:

```text
guarantee: artifact (identical downloaded artifacts; runtime links against host libraries, so behavior depends on this host)
```

## What happens at `up`

1. devcroft reads `pixi.lock` before running pixi. It validates lock format 7,
   the selected environment and platform, HTTPS URLs without credentials or
   fragments, and any admitted `.pixi/config.toml` keys (such as
   `run-post-link-scripts`). Unpinned or unsupported source specs fail before
   installation.
2. Host-side, `pixi` runs only `--version`. Both `pixi install --locked` and
   text `pixi shell-hook` run inside devcroft's confined `__materialize`
   sandbox:
   - writes only to `~/.local/share/devcroft-artifacts/pixi/<object-id>/`;
   - reaches only the lock's HTTPS hosts (and PyPI build hosts when locked,
     or `[[credentials.broker]]` mirrors for brokered Conda channels);
   - isolated empty `HOME` and macOS keychain services denied (`policy --render`
     shows the full `materialization:` section).
   devcroft checks that `pixi.toml` and `pixi.lock` are unchanged, and seals the
   object read-only. Your project's `.pixi/` directory is never read, written
   or removed.
3. Confined activation rewrites staging paths to the real project root and runs
   once inside confined provisioning: `scripts/activate.sh` and
   `[activation].env` take effect, and `check.py` prints them.

Sandboxes with the same recipe share one read-only object, each with its own
home. The last `rm` reclaims it; `down` keeps it.

## What `policy --render` shows

Every grant is attributed to `provider:pixi`:

- the environment prefix, read-only;
- a POSIX shell: `/bin` and `/var/select` on macOS, or the shell's file and
  its glibc libraries on Linux.

On macOS, the system libraries and frameworks the environment links
(`/usr/lib`, `/System/Library`) are already part of devcroft's baseline, so
pixi adds nothing for them.

`/usr/bin` is never granted. A host `cc`, `gcc` or `git` does not run inside;
a compiler comes from the environment (`c-compiler`) or not at all. The
manifest grants only this project for writing.

### Opt-in macOS SDK headers (`[env.pixi] macos_sdk`)

On macOS hosts only, a Conda-based native C/C++/Rust build that needs Apple
`.tbd` stubs and SDK headers can opt in with:

```toml
[env.pixi]
macos_sdk = true        # or an explicit SDK version such as "15.2"
```

When enabled (it is `false` by default and refused on non-macOS hosts at layer
`config`), devcroft discovers a verified `MacOSX*.sdk` directory, sets
`SDKROOT` and `CONDA_BUILD_SYSROOT` inside the sandbox when unset, surfaces it
in `devcroft doctor`, and adds a **read-only, non-executable** grant on that
`.sdk` directory alone — shown in `devcroft policy --render` as
`host:macos-sdk (no-exec)`. Host Command Line Tools binaries and `/usr/bin`
stay denied.

On Linux, `up` warns that tk's libraries need `libX11`, which is outside that
inventory. It is not granted, so tkinter will not load there. Nothing else in
the sample is affected. macOS prints no such warning.

## What is not available

- **Tasks.** `pixi run check` is unavailable inside: the host's pixi binary is
  not granted. The `[tasks]` entry is deliberately not carried. Run
  `python check.py` directly.
- **Unsupported non-HTTPS or unpinned sources, and brokered PyPI indices.**
  Locked HTTPS Conda channels, hashed PyPI wheels/sdists, `git+https` VCS
  packages, editable project installs (`pixi init --format pyproject`), and
  brokered Conda channels (`[[credentials.broker]]`) are supported under
  confined materialization; `status` and `policy --render` show per-package
  `pin: bytes` vs `pin: version`.
- **Services.** pixi has no service concept, so `[network.services]` under
  `provider = "pixi"` fails at `config`.

## Changing a dependency

Edit `pixi.toml`, then run `pixi lock` on a host that can solve for both
platforms. Review the lock and run `devcroft up --recreate`. Provisioning
downloads the locked packages using the host network; the sandbox's runtime
has no network access.
