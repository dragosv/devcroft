## Why

The coding-agent matrix (`docs/agents.md`) was measured on Linux only. Run on
macOS on 2026-12-06 (macOS 15.8.3 arm64, Seatbelt, devenv provider, dummy
keys), seven of the eleven agents reached their vendor's API as on Linux, and
Antigravity was refused at `up` as documented. Claude Code, Codex and Crush
failed before sending a request. One cause is a gap in devcroft's macOS
baseline, whose comment already says it was never checked against a real
macOS run:

- **A missing file in `/etc` reads as forbidden.** Codex reads
  `/etc/codex/requirements.toml` and Crush `/etc/crush/crush.json` if they
  exist. Neither exists on the host. `/etc` is a symlink to `private/etc`,
  and Seatbelt checks reading a link as `file-read-metadata` on the link
  itself. Nothing grants it, so every path spelled `/etc/...` fails with
  `EPERM` before the lookup reaches `/private/etc`, and both agents stop with
  "Operation not permitted". A missing name under a denied directory
  (`/private/etc`, `/Library`) already fails with `ENOENT`. On Linux the
  mount view has no such file, the open fails with `ENOENT`, and both carry
  on.

The other two are Claude Code's:

- **ICU data.** Claude Code is a Bun binary. Bun's `Intl` uses the system's
  `libicucore`, which the baseline grants (`/usr/lib`), but its data file
  (`/usr/share/icu/icudt76l.dat`) isn't granted. `claude -p` aborted in
  milliseconds with `TypeError: Failed to format a number`. The same binary on
  the host, with a clean environment, reached the API. devcroft grants this
  data only where something names it: an agent recipe's
  `system_data = ["icu"]` (`add-agent-packages`), as opencode's does. This
  change first granted it in the baseline, and withdrew that (design D1).
  Claude Code's recipe is to name it (`add-claude-agent-recipe` 1.3).
- **A fixed temp path.** Claude Code creates `/tmp/claude-<uid>`, Bun's
  `mkdir` isn't redirected by devcroft's macOS library, and the host's `/tmp`
  isn't shared. `CLAUDE_CODE_TMPDIR` moves it.

## What Changes

- The macOS baseline gains a metadata rule on the `/etc` link alone, origin
  `baseline`, so a path through it resolves. Nothing beneath it is granted. A
  missing file then fails with `ENOENT`, as in the Linux mount view, and a
  file that exists stays denied, its contents, its attributes and the
  directory's listing alike. Measured with `sandbox-exec` under
  `(deny default)`: `cat` of a missing file gives `No such file or
  directory`, and `cat /etc/hosts`, `stat /etc/hosts` and `ls /etc` still
  give `Operation not permitted`.
- `policy --render` shows the metadata rule in a section of its own,
  `filesystem.metadata`, so nothing reaches Seatbelt that the render doesn't
  show. Linux has no such rule and renders the section empty.
- `samples/devenv-claude-sample` exports `CLAUDE_CODE_TMPDIR="$TMPDIR"` from
  its `enterShell`, which devcroft runs inside the sandbox. Its README says
  why, and that on macOS the agent still aborts on the ICU data, which no
  recipe names for a closure's Claude Code.
- `docs/agents.md` gains the macOS matrix, measured before and after this
  change, and `docs/known-gaps.md` records what stays different on macOS.

## Capabilities

### New Capabilities

- (none)

### Modified Capabilities

- `policy` (`add-mvp-core`): the macOS baseline resolves the `/etc` link, so
  a missing file under `/etc` reads as missing, and `policy --render` shows a
  metadata-only rule in its own section.

## Impact

- **Code:** `src/policy/mod.rs` (`KEEPER_SYSTEM_METADATA`, the macOS
  `KEEPER_SYSTEM_READ` comment, a `filesystem_metadata` list on
  `CompiledPolicy`),
  `src/policy/capability_set.rs` (the Seatbelt rule), `src/policy/render.rs`
  (the section), and their tests. Serialized policy artifacts gain a field
  that defaults to empty, so an artifact from the previous release still
  reads.
- **Samples:** `samples/devenv-claude-sample` (`devenv.nix`, `README.md`).
- **Docs:** `docs/agents.md`, `docs/known-gaps.md`, and the macOS baseline's
  comment.
- **Boundary:** a widening on macOS only. The `/etc` link's own attributes
  and target become readable.
  Whether a name exists under `/etc` was already observable through
  `/private/etc` (`ENOENT` against `EPERM`), and is now observable through
  `/etc` too. Nothing under `/etc` becomes readable, not even a file's
  attributes. No credential directory and no path a baseline denial names is
  touched. Linux is unchanged.
- **Other changes:** none amended. `remove-manifest-filesystem`'s origin list
  already contains `baseline`. Its effective-grant check (D11) checks grants,
  and the metadata rule isn't one (design D3). Claude Code's ICU data and
  temp variable, for a recipe-installed Claude Code, are
  `add-claude-agent-recipe` task 1.3.
