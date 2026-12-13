## Context

`docs/agents.md` measured eleven coding agents inside devcroft sandboxes on
Linux (2026-10-18) and lists macOS as not measured. On 2026-12-06 the same
procedure ran on macOS 15.8.3 arm64 (Seatbelt, devenv 2.4.0, nix 2.31.5),
with `devcroft` built from `dev` at `e836857`. For each sample: `up` with a
dummy key, `<agent> --version`, one prompt, the proxy's verdicts, `down`.

| Agent | Result as committed |
|---|---|
| OpenCode, Copilot, Aider, Goose, Amp, Cursor, Qwen Code | Reached the vendor's API and were refused for the key. Same refused hosts as on Linux. |
| Antigravity | Refused at `up`: `network.loopback = "any"` is Linux-only (documented). |
| Claude Code | Aborted at once: `TypeError: Failed to format a number` (Bun 1.4.3). |
| Codex | `Failed to read requirements file /etc/codex/requirements.toml: Operation not permitted`. |
| Crush | `open /etc/crush/crush.json: operation not permitted`. |

Diagnosis, each step measured:

- **Claude Code.** The same binary, run on the host with `env -i` and a
  scratch `HOME`, reached the API (`Invalid API key`). Inside, `why` showed
  `/usr/lib` (and so `libicucore`) granted by `baseline` and `/usr/share/icu`
  denied. With `/usr/share/icu` granted for the test, the crash went away and
  the next failure was `EPERM: mkdir '/tmp/claude-501'`. Claude Code creates
  that directory by a fixed path. The redirect library moved a shell's
  `mkdir -p /tmp/x` into the sandbox's `TMPDIR`, and didn't move Bun's. The
  binary is ad-hoc signed without the hardened runtime, so dyld loads the
  library. Why Bun's call escapes it isn't established. With
  `CLAUDE_CODE_TMPDIR` set to the sandbox's `TMPDIR`, Claude Code reached the
  API, allowed `api.anthropic.com` ten times and refused Datadog, as on Linux.
- **Codex and Crush.** Neither `/etc/codex` nor `/etc/crush` exists on the
  host. Granting `/private/etc` didn't help, because the agents open the
  `/etc/...` spelling. Granting `/etc` for the test let both reach their
  APIs and get a 401, with the refused hosts of the Linux matrix.
- **Why `/etc` and not `/private/etc`**, measured with `sandbox-exec` under
  a `(deny default)` profile shaped like the library's (`/` readable,
  metadata on the ancestors of granted paths, nothing for `/etc`):

  | Probe | No rule | Metadata on the `/etc` link | Metadata on both subtrees |
  |---|---|---|---|
  | `cat /etc/<missing>/x` | `EPERM` | `ENOENT` | `ENOENT` |
  | `cat /private/etc/<missing>/x`, `cat /Library/<missing>/x`, `/opt/…`, `/usr/local/etc/…` | `ENOENT` | `ENOENT` | `ENOENT` |
  | `cat /etc/hosts`, `ls /etc/` | `EPERM` | `EPERM` | `EPERM` |
  | `stat /etc/hosts`, `test -e /etc/hosts` | `EPERM`, false | `EPERM`, false | size 214, true |
  | `readlink /etc` | refused | `private/etc` | `private/etc` |

  So Seatbelt doesn't refuse the lookup of a missing name in a denied
  directory: that already answers `ENOENT`. It refuses reading the `/etc`
  symlink, which it checks as `file-read-metadata` on the link, and every
  `/etc/...` path stops there. `/tmp` and `/var`, the root's other links
  that matter, already have that metadata: private temp's rule and the
  library's ancestor rule for the `/var/db/dyld` grant.

The macOS `KEEPER_SYSTEM_READ` comment says the list was derived from nono's
group and "not live-verified against a running Seatbelt keeper". This is the
first agent run against it.

## Goals / Non-Goals

**Goals:**

- Codex and Crush run on macOS as on Linux, through the samples as
  committed.
- The fix widens the macOS baseline by the least that the measurement
  supports, and `policy --render` shows all of it.
- A sandbox test pins the fix, with a control, and fails without it. It
  also pins that the ICU data stays out of the baseline.
- `docs/agents.md` carries the macOS matrix, before and after.

**Non-Goals:**

- Claude Code on macOS through `devenv-claude-sample`. It needs the ICU
  data, which devcroft grants only where something names it (D1, withdrawn).
  A recipe-installed Claude Code gets it from its recipe
  (`add-claude-agent-recipe` 1.3); a closure's doesn't.
- Antigravity on macOS. It needs a per-sandbox loopback, which macOS doesn't
  have.
- A file that exists on the host under a denied directory reads as `EPERM`
  on macOS, where the Linux view answers `ENOENT`. No measured agent hit one.
  Recorded as a gap.
- `/home`, the root's one other symlink (to `/System/Volumes/Data/home`),
  stays unresolvable. No measured agent used it.
- Linux without mount isolation, where Landlock answers `EACCES` for a
  missing file in an ungranted directory. That's the degraded fallback, and
  it's already surfaced as degraded.
- Why Bun's `mkdir` isn't redirected. Recorded as a gap. The sample's
  variable covers the one agent that hit it.
- Real keys, logins and tool use. Those are the next two steps of the agent
  proof (a deterministic loop, then a real-key run), not this change.

## Decisions

**D1. Withdrawn: `/usr/share/icu` stays out of the macOS baseline.** This
change first granted it there, read-only: `libicucore` is granted as part of
`/usr/lib` and is useless without its data. Meanwhile `add-agent-packages`
settled the model for host system data on macOS: a closed list devcroft owns
(`icu`, `locale`), each name granted read-only only where something names it,
an agent recipe as `system_data` with origin `agent:<recipe>`. opencode's
recipe names `icu` that way, and Claude Code's recipe is to
(`add-claude-agent-recipe` 1.3). A baseline grant would give every macOS
sandbox what two recipes ask for, and make `system_data = ["icu"]` a no-op.
So the baseline keeps its read list, and a session reading the ICU data is
refused, which the sandbox test pins. The cost is
`devenv-claude-sample` on macOS: its Claude Code comes from the closure, not a
recipe, and still aborts (Non-Goals).

**D2. The `/etc` link gets metadata, and nothing beneath it does.** The
rule is `(allow file-read-metadata (literal "/etc"))`: the link itself, not
its subtree, and not `/private/etc`. The measurement shows it's exactly
what lets a path through `/etc` resolve, and that a missing name beneath
then answers `ENOENT` as it already did under `/private/etc`. A file that
exists stays denied, contents, attributes and listing alike. That gives the
sandbox the Linux view's answer for a file that doesn't exist. For one that
does, macOS answers `EPERM` where Linux answers `ENOENT`, which is a gap
(Non-Goals). A session learns the link's target, which every macOS host
shares, and whether a name exists under `/etc`, which `/private/etc`
already told it.

Alternatives:

- **Metadata on the `/etc` and `/private/etc` subtrees.** This change's first
  draft. It fixed both agents too, and it exposed the size, mode and times of
  every file under `/etc`. Rejected once the table above showed the link
  alone suffices.
- **Read `/etc` in full.** Simpler, and it also fixed both agents. Rejected:
  it exposes `hosts`, `ssh` configuration and every other host setting, and
  makes macOS read what the Linux view hides.
- **Translate `EPERM` into `ENOENT` in the redirect library.** The library
  can't tell a missing file from a denied one without the same metadata
  grant, and Bun has already shown that a runtime can bypass the library.
- **Per-agent grants** (`/etc/codex`, `/etc/crush`). They can't be written:
  devcroft drops a grant for a path that doesn't exist, and the point is that
  these paths don't.

**D3. A metadata-only list on the compiled policy.** `CompiledPolicy` gains
`filesystem_metadata: Vec<AnnotatedValue>`, serialized with
`#[serde(default, skip_serializing_if = "Vec::is_empty")]`, so an artifact
from the previous release reads as an empty list. `compile` fills it on macOS
with `/etc`, origin `baseline`. Each entry means the path's own metadata,
never its subtree's. On macOS, `CapabilityPlan::to_capability_set` emits
one `(allow file-read-metadata (literal "<path>"))` platform rule per entry,
verbatim: canonicalizing `/etc` would name the directory and leave the link
unresolvable. It goes before devcroft's deny rules (`deny_writes`,
`protect_local_temp`), so under Seatbelt's last-rule-wins any later denial
still wins. The list isn't a read grant: exec scoping and the Linux mount
view don't see it. `policy --render` prints it as `filesystem.metadata`,
after `filesystem.deny`, on both platforms. Linux prints `(none)`, so the
section's absence is explicit, as `unix_socket.bind` is. `why` takes no
metadata operation and keeps answering `DENIED` for a read under `/etc`.
The materialization context keeps it, as it keeps every baseline rule, and
renders it as `materialization.filesystem.metadata`.
`remove-manifest-filesystem`'s effective-grant check (D11) doesn't cover
this list, and needn't: it checks grants against baseline denials, and an
entry here is no grant. It comes from the baseline alone, never from a
manifest, provider or recipe, names one path verbatim, and is emitted before
every devcroft denial, so a denial that meets it wins. Canonicalizing it for
the check would name `/private/etc`, which is the wrong path to compare.

**D4. Claude Code's temporary directory comes from the sample.**
`samples/devenv-claude-sample/devenv.nix` exports
`CLAUDE_CODE_TMPDIR="$TMPDIR"` from `enterShell`. devcroft runs that script
inside the sandbox, where `TMPDIR` is the sandbox's own, and sessions inherit
the result. Measured on 2026-12-06, with the ICU data granted for the test:
the variable reached the session and `claude -p` reached the API. Without
that grant (D1) the agent aborts before it gets there, so on macOS the
variable is necessary, not sufficient. It's harmless on Linux, where `TMPDIR`
is the sandbox's too. devcroft itself sets no agent-specific variable: that
belongs to the project here, and to a recipe's `launch.env`
(`add-claude-agent-recipe` 1.3).
Alternatives: share the host's `/tmp` (rejected, `docs/decisions.md`), or
make the redirect library reach Bun (cause unknown, recorded in
`docs/known-gaps.md`).

**D5. The matrix is re-run, and published with its procedure.** The same
procedure as Linux, on macOS, before and after this change, for all eleven
agents. Claude Code's row is expected to stop on the ICU data (D1). Each
row records the version, the result, the allowed and refused hosts, and
anything the agent needed. `docs/agents.md` gets a macOS section
and loses "macOS: not run" from its list of what wasn't measured.

## Risks / Trade-offs

- [The link's metadata reveals something] → Its target, `private/etc`, is
  the same on every macOS host. Which names exist under `/etc` was already
  observable through `/private/etc`. The render shows the rule.
- [Another agent needs another root symlink resolved] → The same rule shape,
  added with a measurement. `/home` is the one left, named in Non-Goals.
- [Golden renders change] → Two golden files and a few render strings gain
  the new section. They're updated in the same change.

## Migration Plan

No user action. The next generation of a running sandbox picks up the rules
at `up --recreate`, or at `up` on a stopped sandbox. An artifact from the
previous release renders with an empty metadata section. Rollback is a
revert. `CompiledPolicy` doesn't deny unknown fields, so an older build reads
an artifact this change wrote and ignores the list. Its render of a running
sandbox from this change then omits the metadata rule that keeper enforces,
until the sandbox is recreated by the older build.

## Open Questions

- Does any agent read a file that exists on the host under a denied
  directory, where macOS's `EPERM` and Linux's `ENOENT` would make it behave
  differently? Answered by each new matrix run.
