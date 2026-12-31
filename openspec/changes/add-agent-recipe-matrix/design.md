## Context

`agent run` starts an agent from a read-only object that devcroft downloads,
verifies and publishes from a recipe (`add-agent-packages`). Embedded recipes
are generated from `agents/seed.toml` and gated at `up` by
`agents/qualification-record.toml`, where a row qualifies only when every
mandatory probe ran and passed. User recipes in
`$XDG_CONFIG_HOME/devcroft/agents/` use the same schema and aren't gated.

Today the catalog has `claude-code`, `goose` and `opencode`. The record has
rows for `goose`, `opencode` and the `fx` comparator, all unqualified:
`osc7501-transport` isn't implemented, and `workspace-edit-test` needs
`fake-llm` to speak the agent's provider API.

Everything else known about the other agents comes from closure samples
(`docs/agents.md`): which host each reaches, which variable moves its
endpoint, which header carries its key, and which hosts it tries that a
sandbox refuses harmlessly. Those were measured on older versions
(2026-11-15). The vendors' current releases, as of 2026-12-13:

| Agent | Version | macOS arm64 artifact | Published digest |
|---|---|---|---|
| Codex | `rust-v0.177.4` | `codex-aarch64-apple-darwin.tar.gz` (GitHub) | GitHub asset digest |
| Crush | `v1.0.0` | `crush_1.0.0_Darwin_arm64.tar.gz` (GitHub) | GitHub asset digest, `checksums.txt` |
| Copilot CLI | `v1.0.125` | `copilot-darwin-arm64.tar.gz` (GitHub) | GitHub asset digest, `SHA256SUMS.txt` |
| Amp | `0.0.1797177637-gd129ff` | `@ampcode/cli-darwin-arm64` npm tarball | npm `integrity` (SHA-512) |
| Cursor agent | `2026.12.10-bbb5732` | `downloads.cursor.com/lab/<v>/darwin/arm64/agent-cli-package.tar.gz` | Vendor `.sha256` file (verified 2026-12-31) |
| Qwen Code | `0.29.10` | `@qwen-code/qwen-code` npm tarball, plus Node ≥ 22 | npm `integrity`; nodejs.org `SHASUMS256.txt` |

## Goals / Non-Goals

**Goals:**

- A recipe for each agent that can be packaged as a self-contained object,
  started by `agent run` from a user copy on `macos-arm64`.
- A row per recipe that says exactly what was measured, on which host, and
  what wasn't, and that stays unqualified until the missing probes exist.
- Nothing claimed that wasn't run: a probe this host can't run is
  `skipped`, a probe with no way to decide is `unknown`.

**Non-Goals:**

- Qualifying any recipe. That needs `osc7501-transport` and a
  `fake-llm` per provider API, both owned by other changes.
- Linux artifacts and rows. No Linux host is measured here; the recipes
  ship `macos-arm64` only.
- `agent acp` launch rows.
- Aider and Antigravity (D8).

## Decisions

**D1. Pin the vendors' own releases, one platform.** Each recipe pins the
release in the table above for `macos-arm64` only. A native tarball is an
`archive` artifact; an npm package is an `archive` (`tar.gz`) whose files sit
under `package/`. Alternative: the nixpkgs build each closure sample uses.
Rejected: an agent recipe is the vendor's artifact by design
(`add-agent-packages`), and nixpkgs lags and is unfree for four of these.

**D2. Integrity rests on what the vendor publishes.** `artifact-integrity`
passes when the recipe's SHA-256 equals a digest the vendor publishes for that
file: GitHub's asset digest or the release's checksum file, or, for npm, the
SHA-512 `integrity` the registry publishes, checked on the downloaded tarball
before its SHA-256 is pinned; for Node, nodejs.org's `SHASUMS256.txt`. Cursor
publishes a `.sha256` file alongside the pinned archive, discovered and
verified on 2026-12-31. When a vendor provides no published digest the
probe stays `unknown`, with a note. Alternative: treat
a pin at first download as `pass`. Rejected: it proves only that two
downloads agree, which isn't what the probe claims.

**D3. Brokering, per agent, re-measured on the pinned version.** The
starting point is `docs/agents.md`'s tables:

- Crush: `api.anthropic.com`, `x-api-key`, `ANTHROPIC_API_KEY`,
  `ANTHROPIC_API_ENDPOINT`.
- Amp: `ampcode.com`, `Authorization`, `AMP_API_KEY`, `AMP_URL`.
- Qwen Code: `api.openai.com`, `Authorization`, `OPENAI_API_KEY`,
  `OPENAI_BASE_URL`, with OpenAI auth selected (`--auth-type openai` on
  0.23.4; an environment variable if the pinned version reads one).
- Copilot CLI: `COPILOT_GITHUB_TOKEN`, `COPILOT_API_URL`,
  `placeholder = "github_pat_{}"`. Which upstream the endpoint replaces
  (`api.github.com` or `api.githubcopilot.com`) wasn't settled; the
  measurement decides the broker host, and the other host goes in `hosts`.
- Codex: 0.161.0 took its endpoint only from config
  (`-c openai_base_url=…`), not from `OPENAI_BASE_URL`. If 0.177.4 reads a
  variable, the recipe uses it. If not, a recipe has no way to pass the
  broker endpoint as an argument, and this change adds one:
  `[auth.<mode>.broker] endpoint_args`, a list appended to the entrypoint
  whose `{endpoint}` the keeper replaces with the broker URL. That would be a
  spec addition here, decided by task 2.1's measurement, not before.
  Measured 2026-12-13: Codex 0.177.4 ignores `OPENAI_BASE_URL`,
  `CODEX_BASE_URL` and `OPENAI_API_BASE` (no request reached a local
  listener), and with `-c openai_base_url=http://127.0.0.1:<p>/v1` it sent
  `GET /v1/responses` (WebSocket upgrade) and then `POST /v1/responses` with
  `Authorization: Bearer`. So the recipe uses `endpoint_args`. `agent run`
  computes the URL from `Meta` (the proxy port and the broker's index in
  `brokers`, the order `up` exported them in) with the same
  `proxy::broker_endpoint`, and puts the arguments before the user's own.

`broker-route` passes when, with a dummy key, the proxy log shows the
agent's model request on `broker<n>` (a 401 from the vendor is expected), no
direct `CONNECT` to the brokered host carried the request, and the sandbox's
environment never held the key.

**D4. Cursor ships without a broker.** Cursor sends even a loopback endpoint
as a `CONNECT` tunnel and trades its key for a session token on the first
call (`docs/agents.md`), so a broker can't route it and wouldn't keep access
out of the sandbox. Its recipe's default mode is `login`, with the state
paths the pinned version writes, measured. `broker-route` is `fail` with that
reason. Alternative: a mode that delivers `CURSOR_API_KEY` into the sandbox.
Rejected here: recipes have no delivered-key mode, and adding one is a
custody decision for `add-agent-packages`, not a packaging detail.

The pinned Cursor package's shell launcher invokes its bundled, signed Node
with `--disable-sigusr1` and `index.js`. The recipe uses that entrypoint;
Node carries the DYLD entitlement. The tree-sitter-bash prebuilds for macOS x86_64, Linux and Windows
are omitted by path. With `AGENT_CLI_CREDENTIAL_STORE=file` the
macOS credential store is `.cursor/auth.json` in the sandbox HOME.

**D5. Qwen Code carries its own Node.** The npm bundle (`cli-entry.js`, no
required dependencies) declares `node >= 22`. The recipe pins Node's current
LTS `darwin-arm64` tarball from nodejs.org as a second artifact, and the
entrypoint is `[<node>/bin/node, package/cli-entry.js, …]`. Its optional
native modules (`node-pty`, `sharp`, clipboard, Bun) aren't pinned: the
measurement records what the agent does without them. Node's official build
is hardened and carries the DYLD entitlement, so it needs no re-signing.

Measured on macOS 27.3 (2026-12-31): the pinned npm tarball also includes
four OpenTUI libraries directly. The macOS arm64 dylib is linker-signed
ad-hoc and declares macOS 13.0. The unsigned macOS x86_64 dylib and two Linux
ELF libraries fail the platform's header check. The recipe uses exact
`omit_files` paths for those three files. The archive digest covers the
entire download, skipped bytes count against extraction limits, and ABI
checks still apply to every installed file. Node 24.24.0 is a thin arm64
Mach-O with minimum macOS 13.5 and the DYLD entitlement.

**D6. Re-sign where the vendor's signing drops the redirect.** For each
pinned Mach-O, `codesign -d --entitlements` (measurement only) records the
flags and entitlements. An artifact whose executables are hardened without
`allow-dyld-environment-variables` declares `macos_signature = "adhoc"`, and
the row's `object_digest` records the re-signed object
(`add-agent-adhoc-resign`). An agent that checks its own signature can't
declare it; the measurement shows which.
Measured 2026-12-14: Copilot CLI 1.0.125 is a Node single executable
application and aborts at start once an inserted library loads (re-signed),
so it can't take the redirect, and its recipe keeps the vendor's signature.

**D7. Rows follow the existing procedure.** Each row is keyed
`(recipe, version, artifact digest, devcroft version, seatbelt macos-<v>,
macos-arm64, agent run, default auth)`. Probes are measured as the `goose`
and `opencode` rows were: integrity per D2; `header-abi` from the header
check at materialization and `otool -L`; `readonly-object` and
`path-unchanged` from the started object; `sandbox-exec` from a headless
run under Seatbelt that reaches its first model request; `broker-route`
per D3. `workspace-edit-test` and `osc7501-transport` are `skipped` with
the reason. `docs/agents.md`'s generated table is regenerated from the
record.

**D8. Aider and Antigravity are deferred, with the property that fails.**
Aider is a Python application with dozens of wheels and no self-contained
release; a recipe would need a Python runtime plus a resolved set of wheels,
a new artifact shape. Antigravity needs `network.loopback = "any"`, which is
Linux-only, so it can't run on `macos-arm64`, and no Linux host is measured
here. Both are recorded in `docs/decisions.md` with what would change the
answer. Re-measured 2026-12-23 with agy 1.6.3, now published on GitHub with
asset digests: on macOS its language server's bind on `127.0.0.1:0` is still
refused, with no flag for the port, so the deferral stands until a Linux
host is measured.

**D9. Codex runs from its package layout, with its own sandbox off.**
Measured 2026-12-22 on macOS 27.3 against `fake-llm`'s Responses API:
Codex 0.177.4's default model offers only Code Mode's `exec`, which runs
`codex-code-mode-host` from beside the executable; the bare
`codex-aarch64-apple-darwin.tar.gz` lacks it, so no command could run. The
same release's `codex-package-aarch64-apple-darwin.tar.gz` (GitHub asset
digest) carries `bin/codex`, `bin/codex-code-mode-host` and `codex-path/rg`,
and the recipe pins it. Codex then wraps each command in its own Seatbelt
profile through `/usr/bin/sandbox-exec`, which can't start inside devcroft's
("Operation not permitted"), so the recipe sets
`sandbox_mode="danger-full-access"` and devcroft is the only boundary;
Codex's approval prompts are unchanged. `analytics.enabled=false` and
`features.plugins=false` stop its direct `CONNECT`s to `ab.chatgpt.com`,
`api.github.com` and `chatgpt.com`. These settings travel as `[launch] args`,
literal arguments before the endpoint and the user's own, because
`endpoint_args` is for the broker endpoint and Codex reads TOML, not JSON.
`check_for_update_on_startup=false` stops the TUI's `api.github.com` check.

**D10. Codex's TUI reads the placeholder through a custom provider.**
`CODEX_API_KEY` reaches only `codex exec`. The TUI, with the built-in
`openai` provider, loads its key from `$CODEX_HOME/auth.json` and otherwise
opens a sign-in screen (measured 2026-12-22). A provider whose
`requires_openai_auth` is false (the default for a custom one) skips that
screen and reads the variable its `env_key` names. So the broker's
`endpoint_args` select `model_provider="devcroft-broker"` and define it:
`base_url` the broker plus `/v1`, `env_key = "CODEX_API_KEY"`,
`wire_api = "responses"`, `supports_websockets = false`. That's data in the
recipe, not a new mechanism. Rejected: having `up` write `auth.json` with
the placeholder, which needs a new recipe field that writes a credential
file into `HOME` at every `up` and gives the same result. Measured with it
against `fake-llm`: both `exec` and the TUI ran a turn with the default
model and requested only `POST /v1/responses`, and no WebSocket attempt was
made. Cost: any `-c` makes Codex run its app server embedded rather than
shared, and the TUI says so in one warning at every start. Not measured:
whether features keyed to the `openai` provider (ChatGPT account features,
the remote model catalog) are missed with an API key.

**D11. pi's endpoint goes into its own file at each `up`.** pi 1.11.0
(`earendil-works/pi`) is a seventh recipe, `macos-arm64` only. It ignores
`ANTHROPIC_BASE_URL` and takes its endpoint only from a literal in
`~/.pi/agent/models.json` (measured 2026-12-24), while the broker's port is
new each time the proxy starts. `[launch.home_json]` can't carry it: its
values are fixed and it never replaces one. So the broker gets
`endpoint_json`, keyed like `home_json`, whose `{endpoint}` `up` replaces with
the URL it exports as `endpoint_env`. It goes through the same safe update,
in the same pass, as `home_json` and `approve_placeholder`.

- **It overwrites its own key.** An address from an earlier `up` is dead, and
  a brokered host is reachable only through the broker, so there is no value
  of the user's worth keeping there. Other keys survive.
- **A file it can't update is a warning, not a failed `up`.** The agent's
  direct requests are then refused by the proxy, so nothing opens; the
  warning says so and how to recover.
- **One auth mode only, for now.** After a switch to a mode without the
  broker, the dead address would stay in the file. No recipe needs both, so
  the parser refuses the combination instead of leaving it to be found.
- **No overlap.** A key equal to, above or below another key `up` writes is
  refused, so the result never depends on write order.

Rejected: a wrapper script that writes the file at launch, which would need
an executable that isn't the vendor's in the object. Rejected: a fixed proxy
port, which two sandboxes would compete for.

pi has no qualification row yet. All its probes were measured on macOS 27.3,
but the model turns only against `fake-llm`, which never qualifies a recipe.

## Risks / Trade-offs

- [A Node-based package carries a fat Mach-O or a native addon the header
  check refuses] (`verify_object_headers` refuses universal binaries) →
  Recorded as `header-abi` `fail` with the file named, and the recipe is
  kept only if the agent runs without that file; never by loosening the
  check here.
- [The pinned versions move quickly] (Amp and Cursor publish daily) → A row
  names its exact artifact digest; a newer release is a new recipe version
  and a new row, never an edit of this one.
- [A vendor's endpoint variable changed since 2026-11-15] → Every broker
  setting is re-measured on the pinned version (D3); a silent fallback to
  the vendor host shows as a refused `CONNECT` in the proxy log.
- [Downloads are large] (Copilot, Cursor, Node) → Measured once into the
  user's store; the change adds no CI download.

## Migration Plan

New recipes only; nothing existing changes. `up` keeps refusing the
embedded recipes because their rows are unqualified. Rollback: remove the
recipes and rows.

## Open Questions

- Does Codex 0.177.4 read its endpoint from a variable (D3)?
- Which host does Copilot's `COPILOT_API_URL` replace (D3)?
- Which of the six vendor binaries are hardened without the DYLD
  entitlement (D6)?
