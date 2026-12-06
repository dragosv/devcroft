## Context

Read against `dev` at `09eb022`, and rechecked at `98661bd` (the Swift
exclusion), which changes nothing cited here. The decision note and its
adversarial review are dated 2026-12-04. An earlier draft of the decision also made the
interactive shell configurable. The review asked for that to be split out, and
it is not part of this change.

What the code does today:

- `Filesystem::default()` is `allow = ["."]`. `policy::compile` maps each entry
  to `Origin::Manifest("filesystem.allow" | "filesystem.read" |
  "filesystem.deny")`. The workspace grant is that default.
- `validate::check_filesystem` refuses a deny outside every grant
  (`UselessDeny`). `capability_set::check_no_deny_overlaps_allow` refuses a deny
  inside a grant, an exact match included, at `up` and at `policy --render`,
  with no platform gate. No non-empty `deny` compiles.
- `SENSITIVE_PATHS` (`~/.ssh`, `~/.aws`, `~/.config/gcloud`, `~/.kube`) are
  baseline-denied unless a manifest grant covers them, and
  `Warning::SensitivePath` flags that case.
- `paths::is_within` compares path strings lexically and never across roots, so
  `is_within("~/.ssh", ".")` is false by design. A project root at `$HOME`, or
  at any ancestor of a denied path, gets `.` granted read-write while the
  overlap check sees nothing. Landlock can't subtract the denial. This comes
  from reading the code and hasn't been measured (task 1.2).
- `resolve_sandbox_name`, the implicit name for `down`, `rm`, `logs`, `exec`,
  `shell`, `ssh` and `proxy`, parses the whole manifest.
- `policy --render` and `why` prefer the digest-verified artifact the last `up`
  wrote. `Origin` deserializes any `manifest:<key>`. When the policy they
  rebuild is incomplete, `why` prints `UNKNOWN` and exits 1.
- `capability_set::check_no_deny_overlaps_allow` compares the compiled lists'
  strings with `is_within`, before any entry is resolved. A grant that reaches
  a denied path through a symlink, or under another spelling, passes it.
- `trust_store::resolve` grants, read-only, a PEM bundle that the provider's
  environment names outside every grant. It reads at most 4 MiB of the file,
  refuses one under `HOME`, one with no `BEGIN CERTIFICATE` marker in that
  prefix and one with `PRIVATE KEY` in it, and then grants the whole file. Its
  refusal suggests `[filesystem] read`.
- Confined materialization compiles a policy of its own
  (`CompiledPolicy::for_materialization`): the baseline rules, its staging and
  temporary directories, the inputs, the installer, the trust store and, for a
  lock with editable or path dependencies, the project directory read-only,
  with `materialization:<provider>` origins. It carries no manifest grant.
- Fleet resolves `.` against the agent's clone and adds `fleet:clone` for a
  monorepo root (`AgentLaunch::in_repository`).
- `init` writes a commented `[filesystem]` example into every new manifest.
- Four other messages point at the section: the first macOS `up` says "add
  /tmp to [filesystem].allow" (`src/lifecycle/up.rs`), a failed provisioning
  hook says "grant what else it needs in devcroft.toml ([filesystem], ...)"
  (`src/lifecycle/attribution.rs`), `warn_unreachable_exported_path` says
  "grant it in [filesystem] read" (`src/lifecycle/up.rs`), and the
  `PostToolUseFailure` hook tells Claude Code that the policy is
  "devcroft.toml ([filesystem] allow and read, ...)" (`src/agent_hook.rs`).
- `[ssh] forward_agent = true` adds the host's `SSH_AUTH_SOCK` to
  `filesystem.read`, and to the Unix socket binds, with origin
  `manifest:ssh.forward_agent` (`src/lifecycle/up.rs`). The key is a boolean,
  and the path comes from the variable, not the manifest.
- Every `fleet` subcommand parses the whole manifest (`discover_manifest` in
  `cli_fleet_linux`). Only `fleet up` uses more than `[sandbox].name` and the
  project root.
- When `policy --render` can't use the artifact (missing, or its digest no
  longer matches `Meta.policy_digest`), it rebuilds the policy from the
  current manifest and `Meta`, and reports the result as `Complete`.
- Samples: `devbox-citytime`, `flox-clap`, `nix-go` and `nix-probe` write
  `allow = [".", "/tmp"]`. `mise`, `mise/macos-arm64`, `pixi`, `pixi-go` and
  `swift-spm` write `allow = ["."]`. `flox-rustup` and `nix-flake` carry the
  table commented.

## Goals / Non-Goals

**Goals:**

- No key in `devcroft.toml` can name a host path to grant.
- devcroft grants the workspace on both platforms, with no configuration.
- A legacy manifest fails loudly wherever it would build or inspect a
  generation, and never blocks teardown.
- Every remaining path-bearing grant has an origin devcroft owns, a fixed
  check, and a row in `docs/invariants.md`.

**Non-Goals:**

- A replacement passthrough of any kind.
- Hostile-code isolation. The tier is still accident protection.
- Reproducibility on its own. Removing host grants removes one source of
  undeclared inputs. It doesn't make builds identical.
- A configurable shell. That's a separate decision, covering `config`, `exec`,
  `ssh`, `lifecycle` and `base-runtime`.
- Access to Git metadata outside the workspace (D10).

## Decisions

**D1. The invariant is precise, not absolute.** It reads: *no key in
`devcroft.toml` names a host path to grant.* The review offered an absolute
alternative: no host path requested by the project, directly or indirectly.
That's rejected. The repository influences the provider's environment (a flake
sets `SSL_CERT_FILE`), the lock decides which store paths exist, and an
artifact-tier provider declares host libraries. devcroft derives and checks
each of those grants itself. The remaining path-bearing grants:

| Origin | Path comes from | Check |
|---|---|---|
| `workspace` | the discovered project root | the root itself, nothing above it (D2, D3) |
| `baseline` | devcroft's constants | fixed list |
| `runtime:gen-N` | devcroft's runtime directory | fixed, read-only |
| `provider:<name>` | provider resolution | store roots or declared libraries, read-only |
| `trust-store` | the provider's environment | a bundle devcroft writes from the certificates it parsed; the named file is never granted (D12) |
| `identity`, `pid-namespace`, `fleet:clone` | devcroft | fixed |
| `manifest:ssh.forward_agent` | the host's `SSH_AUTH_SOCK`, when `[ssh] forward_agent = true` | that one socket, read-only, only when the boolean opts in |
| `tools:<provider>` | the user's tooling layer, until `remove-tooling-layer` lands | store roots, read-only; from the user configuration, never the manifest |

The table lists a session policy's origins. The confined materialization
policy keeps its own: `baseline`, `runtime:gen-N`, `provider:<name>`,
`trust-store`, `materialization:<provider>` and
`materialization:<provider>:<backend>` (D2). A session policy's grants also
pass the effective-grant check (D11).

A key may select a resource that devcroft resolves itself, to a fixed shape,
without the manifest naming a path. `[ssh] forward_agent` is such a key and has
already shipped. Its origin keeps its name, so it's the one `manifest:` origin a
filesystem rule can still carry. `add-pixi-macos-sdkroot`'s `macos_sdk` and
`add-agent-packages`' `agent:<recipe>` rules are the next two. A key or rule
like that joins the table, with its origin, before it ships. A key that takes a
path string never qualifies.

**D2. The workspace grant is devcroft's rule.** The new
`Origin::Workspace` renders as `workspace`. `compile` adds `.` read-write with
that origin, so `compile` stays a pure function of the manifest. The value is
resolved against the project root in the same place as today
(`resolve_and_validate`), so both spellings reach the backend on macOS and the
mount view gets the canonical target on Linux. Baseline denials still win, and
`with_read_only_artifacts` still makes `.devcroft/<name>/` read-only except
`home` and `run`. This absorbs `add-manifest-approval` D6, so this change
doesn't depend on that one.

The rule is the session policy's: the one the keeper applies to itself and its
sessions, which `policy --render` shows. The provisioning context
(`for_provisioning`) clones it, so it inherits the grant. Confined
materialization (`for_materialization`) doesn't. It keeps only `baseline`
rules from the session policy, so it drops `workspace` exactly as it drops
`manifest:filesystem.allow` today, and its own contract stands: the project
directory read-only, with origin `materialization:<provider>`, and only for a
lock with editable or path dependencies.

A fleet agent's workspace is its clone. Under the minimal-root strategy the
view mounts it at `/workspace`. Under `--host-root` it stays at its host path,
which `add-linux-agent-fleet` records and reports with the strategy. Either
way the grant's origin is `workspace`, and `fleet:clone` is unchanged for a
monorepo.

**D3. A root that overlaps a baseline denial is refused.** `up`,
`policy --render`, `why` and `fleet up` compare the canonical project root with
every baseline-denied path by path components, whether or not that path exists
yet. A denied path is resolved by canonicalizing its deepest existing ancestor
and appending the remaining components. A root that equals, contains or lies
inside a denied path fails at layer `config`, naming both.

Both conditions close a real gap:

- **Paths that don't exist yet.** On a fresh account, `~/.ssh` and devcroft's
  data directory may not exist, and the first `up` creates the data directory
  itself. Comparing only existing paths would let a root at `$HOME` through,
  and Landlock would then grant everything created under it later.
- **A root inside a denied path.** A project at `~/.ssh/proj` gets that subtree
  granted read-write on Linux, while `why` reports it `DENIED` by `baseline`.

The refusal applies on both platforms, although Seatbelt could subtract the
denial: a project at `$HOME` isn't a workspace, and one rule on both platforms
keeps the policy deterministic. It's a new refusal, but the only manifests it
can catch are those whose project root sits at, above or below a credential
directory or devcroft's data directory. A fleet clone lies under
`<repo>/.devcroft/fleet`, so for `fleet up` only the inside direction can
fire.

The root check runs early, before any provider runs, so the common mistake
fails fast and cheaply. It doesn't cover the grants that come later (D11).

**D4. `deny` goes with `allow` and `read`.** Removing it widens nothing,
because no non-empty `deny` compiles (Context). Task 1.1 adds the test that
proves this before the section goes. These fixed protections remain, and none
is configurable:

- devcroft's data directory and the four credential directories, now denied
  unconditionally;
- `.devcroft/<name>/`, read-only except `home` and `run`;
- the manifest, checkout id and Git state protections, which belong to
  `add-manifest-approval` and are unchanged by this change.

The review's alternative was to refuse only absolute and `~` paths and keep
relative narrowing rules. That's rejected for the same reason: a relative deny
always sits inside the workspace grant and fails `DenyOverlapsAllow`. It would
keep a key that can't do anything.

**D5. The legacy table is refused, in any form.** `config::parse` checks for
the `filesystem` key before the unknown-key check and returns
`ConfigError::RemovedFilesystemSection` (layer `config`, exit code 2). An empty
table, `allow = ["."]` alone and a deny-only table are refused the same way.
Ignoring a `deny` silently could leave a user believing a restriction applies,
and accepting `allow = ["."]` as a no-op would leave the table in every
manifest that has it. The message:

- says `[filesystem]` was removed and that the workspace is granted without
  it;
- says data from outside the workspace comes in as a versioned input, meaning
  an immutable commit or a content digest, never a branch, tag or version
  label;
- names no flag, key or command that grants a path.

The refusal applies wherever the full manifest is parsed: `up`, `status`,
`policy --render`, `why`, `doctor`, `fleet up`, and the automatic start in
`exec`, `shell`, `ssh` and `proxy`. `doctor` already exits with code 2 on a
manifest that doesn't parse, and prints the error, which is now this message.
`--file-only` (`add-file-only-workflow`) never opens the manifest, so
a legacy table has no effect there.

**D6. Implicit name resolution reads only the name.** `resolve_sandbox_name`
parses the discovered file as TOML, reads `sandbox.name`, validates it as a
slug, and reads nothing else. So with a legacy manifest:

- `down`, `rm` and `logs` work, with or without an explicit name;
- `exec`, `shell`, `ssh` and `proxy` attach to a healthy sandbox, which keeps
  its policy;
- the same commands against a stopped sandbox reach `maybe_auto_up`, which
  parses the full manifest and fails with the D5 message. `--no-up` skips the
  start;
- every `fleet` subcommand except `fleet up` (`run`, `ls`, `inspect`, `stop`,
  `rm`) reads only the name, since it uses nothing else. A fleet started before
  the migration can still be listed, stopped and removed.

`status`, `policy --render` and `why` keep using `resolve_manifest_strict`, and
need the edited manifest.

**D7. A generation with removed rules is named, never rewritten.** A running
keeper keeps the policy it started with. Once the manifest is edited, `status`
and a plain `up` on that healthy sandbox each print one line: the running
generation still has `manifest:filesystem.*` rules, and `devcroft up
--recreate` applies the current manifest. Both read this from the
digest-verified policy artifact, the same source `policy --render` uses, which
keeps showing those rules with their origins until a new generation starts
(`up --recreate`, or `up` on a stopped sandbox). `Origin` already deserializes
any `manifest:<key>`, and task 3.5 adds a test for it.

`why` follows the same artifact. For a running generation that started with
`[filesystem] read = ["~/.ssh"]`, it answers `ALLOWED` with origin
`manifest:filesystem.read` until the generation is recreated, because that's
what the keeper enforces. The policy spec's `DENIED` for `~/.ssh` holds for a
generation this release compiled, and when no sandbox runs.

A running generation's artifact can't be verified when `Meta` records no
policy digest, or records one whose artifact is missing or no longer matches
(for example after `git clean -fdx` on the host). `policy --render` and `why`
then fall back to rebuilding from the current manifest and `Meta`. Neither
records the generation's `manifest:filesystem.*` rules any more, so that
rebuild is reported as incomplete, naming the artifact, never as `Complete`.
`why` already turns an incomplete policy into `UNKNOWN` with exit code 1, and
the spec now requires it. `status` and a plain `up` can't tell either whether
the generation carries removed rules, so each prints one line saying it can't
confirm the migration, naming the artifact and `devcroft up --recreate`. They
never print the "carries removed rules" line, or nothing, on a guess.

**D8. The rendered section names stay.** `policy --render` keeps its compiled
`filesystem.allow`, `filesystem.read` and `filesystem.deny` sections. They name
the compiled policy's lists, not manifest keys, and every rule's origin says
where it came from. Renaming them would change every golden render and doc for
no gain in what a reader can tell.

**D9. Messages stop pointing at the section.** `init` writes no
`[filesystem]` example. The trust-store refusal's fallback says TLS inside the
sandbox trusts what the tool bundles, and that the environment can provide a CA
bundle. The four other messages (Context) change too:

- the first macOS `up` says that the host's `/tmp` isn't shared and that
  `TMPDIR` is the sandbox's own;
- a failed provisioning hook names `[provisioning.network] allow` for a host,
  and the project's environment for a missing tool or file;
- the unreachable `PATH` entry warning keeps one fallback: provide those
  commands through the environment itself;
- the agent hook describes the policy as the workspace, the environment's
  grants and `[network] allow`, and asks the user only for a network grant or
  an environment change.

`CapabilitySetError::SymlinkEscapesProjectRoot` and its containment check are
deleted. The only project-relative rule left is `.`, which canonicalizes to the
project root by construction, so the check can't fire. The canonical root still
reaches the mount view (D2).

**D10. Git metadata outside the workspace is out of scope, and recorded.** A
linked worktree's `.git` file points into the main checkout's `.git/worktrees/`,
outside the root. Nothing in devcroft grants that path, so `git` from the
project's environment can't find the repository in a worktree's sandbox. Today
`[filesystem]` is the only way to grant it. The decision says that case is
evaluated separately, and that a tool needing one path doesn't justify a
general host-access option. This change records the regression in
`docs/known-gaps.md`, with the workaround (run `git` on the host, or give the
sandbox a full clone), and measures it in task 1.3. The README's worktree
section gets one sentence that says so.

**D11. Effective grants are checked again before the backend.** D3 checks the
root alone. The grants that provider resolution, the trust store, the runtime,
identity, fleet, an agent package and a legacy tooling layer add come later,
and `check_no_deny_overlaps_allow` compares their strings before resolution
(Context). On Landlock a grant that overlaps a denied path makes the denial
ineffective there. So a second check runs on the composed session policy,
after the last grant is added and before any keeper applies it. Each grant is
canonicalized, each baseline-denied path is resolved as D3 resolves it, and
the two are compared by component in both directions: equal, contains, lies
inside. A match fails the command, naming the grant as written, its canonical
path, its origin and the denied path. The layer follows the origin: `config`
for `workspace`, `provider` for `provider:<name>`, `trust-store` and
`tools:<provider>` (provider resolution must not widen the policy), and
`backend` for the rest. Like D3, it applies on both platforms. It replaces
`check_no_deny_overlaps_allow`'s string comparison and keeps its exact-match
case.

`up` and `fleet up` run it. `policy --render` and `why` run it on a policy they
compile, so a refusal is inspectable before `up`. For a running generation
they show the recorded artifact as it is (D7): that's what the keeper
enforces, and refusing to show it would hide it.

**D12. The sandbox gets its own CA bundle.** The trust-store grant is the one
path-bearing grant whose path the repository chooses, through the provider's
environment. Its stated guarantee is that only certificates are exposed, and
the current check doesn't give it (Context): a file with one certificate and
anything else passes, and so does a key past the 4 MiB prefix. So devcroft no
longer grants the named file. It reads the file whole, up to a fixed limit,
and parses its PEM blocks. If the file passes the existing refusals (under
`HOME`, a private key, no certificate), devcroft writes the `CERTIFICATE`
blocks that decode as X.509 certificates into a bundle of its own for the
generation, in the sandbox's own directory, where the session can read it and
not write it. It grants that bundle read-only with origin `trust-store` and
rewrites the variable to name it. A file over the limit is refused with the
one warning, never truncated, and so is a file that can't be parsed. The
system bundle that devcroft names when the environment names none goes through
the same steps. Confined materialization reads the same bundle. Because the
bundle is a copy taken at `up`, a later change to the host's bundle reaches
the sandbox at the next `up`, like the rest of the environment.

## Risks / Trade-offs

- [A project depends on data outside the workspace] → It fails at `up` with
  the D5 message. The fix is a versioned input. There's no deferral key, by
  decision.
- [git in linked worktrees stops working inside the sandbox where a grant made
  it work] → D10: recorded, measured, and left to its own decision.
- [The macOS `/tmp` samples] → On macOS the four samples lose a read-write
  grant of the host's `/tmp`. A tool that writes a literal `/tmp` path is then
  redirected (if it loads the redirect library) or denied. Task 5.1 measures
  each sample on macOS and Linux before the grant is removed.
- [Project roots at `$HOME`] → D3 refuses them. The measurement in task 1.2
  decides whether `docs/known-gaps.md` also records the gap as it exists today.
- [A provider grant that overlaps a denied path, which today compiles] → D11
  refuses it at layer `provider`, naming the path. A provider that depends on
  one fails loudly rather than silently reaching a credential directory.
- [A tool that rejects the rebuilt CA bundle] → The bundle holds the same
  certificates, in PEM, and the variable names it. Task 3.7 runs TLS through
  it with the measured tools (curl, git, Go, Node).
- [Two active changes are written against the section] → Amended here
  (tasks 6.x), so no active change requires a key that no longer parses.

## Migration Plan

1. Land the evidence tasks (1.x) first. They change no behavior.
2. Land config, policy and CLI together, with samples, tests and docs in the
   same series. A sample left with the table would fail `up`.
3. Users edit their manifest and run `devcroft up --recreate`. Until they do, a
   running sandbox keeps working and can be torn down.
4. Rollback is a revert. `Meta` doesn't change. An older build can't parse an
   artifact with a `workspace` origin, so `policy --render` falls back to
   rebuilding the policy from the manifest. A migrated manifest still parses
   there, because the older build's default `allow = ["."]` grants the same
   workspace.
