# Coding agents inside a sandbox

Eleven mainstream coding-agent CLIs, each run inside one devcroft sandbox and
measured on 2026-10-18 (Linux, devenv provider, the agents from nixpkgs via
`devenv.lock`, `network.default = "deny"`). Every one of them starts, reaches
its own vendor's API through the egress proxy, and is refused there for the
dummy key it was given. That last step is the test: a refusal from the real
API means the runtime, the network path and TLS all worked from inside.

Each agent has a sample of its own, linked in the table: the agent in
`devenv.nix`, its key in `[env] forward`, its API host alone in
`network.allow`, and its own configuration in `[env.vars]`. Each was brought
up as committed and refused by its vendor's API for a dummy key. The
multi-provider agents (OpenCode, Aider, Crush) are set up for the one provider
they were measured with; their READMEs say what to swap for another.

## The matrix

| Agent | Sample | nixpkgs | Key | Allow | Refused, harmlessly | Needs |
|---|---|---|---|---|---|---|
| Claude Code 2.1.293 | [devenv-claude-sample](../samples/devenv-claude-sample/) | `claude-code` (unfree) | `ANTHROPIC_API_KEY` | `api.anthropic.com` | `http-intake.logs.us5.datadoghq.com` | — |
| Codex 0.161.0 | [devenv-codex-sample](../samples/devenv-codex-sample/) | `codex` | `CODEX_API_KEY` | `api.openai.com` | `chatgpt.com`, `api.github.com` | `exec --skip-git-repo-check` outside a repo |
| Antigravity CLI (`agy`) 1.4.1 | [devenv-antigravity-sample](../samples/devenv-antigravity-sample/) | `antigravity-cli` (unfree) | `GEMINI_API_KEY` | `generativelanguage.googleapis.com` | `antigravity-unleash.goog`, `play.googleapis.com` | `modelProvider = "gemini"` in its settings; `network.loopback = "any"` (Linux only) |
| OpenCode 1.18.35 | [devenv-opencode-sample](../samples/devenv-opencode-sample/) | `opencode` | the provider's own (here `OPENAI_API_KEY`) | that provider's host | `models.opencode.ai`, `registry.npmjs.org` | — |
| GitHub Copilot CLI | [devenv-copilot-sample](../samples/devenv-copilot-sample/) | `github-copilot-cli` (unfree) | `COPILOT_GITHUB_TOKEN` | `api.github.com`, `api.githubcopilot.com` | — | a fine-grained token (`github_pat_…`) |
| Aider 0.86.1 | [devenv-aider-sample](../samples/devenv-aider-sample/) | `aider-chat` | `OPENAI_API_KEY` | `api.openai.com` | `raw.githubusercontent.com` | `--no-check-update`; a git repo or `--no-git` |
| Goose 1.49.0 | [devenv-goose-sample](../samples/devenv-goose-sample/) | `goose-cli` | `OPENAI_API_KEY` | `api.openai.com` | — | `GOOSE_DISABLE_KEYRING=true`, `GOOSE_PROVIDER`, `GOOSE_MODEL` |
| Amp | [devenv-amp-sample](../samples/devenv-amp-sample/) | `amp-cli` (unfree) | `AMP_API_KEY` | `ampcode.com` | — | — |
| Cursor agent 2026.10.01 | [devenv-cursor-sample](../samples/devenv-cursor-sample/) | `cursor-cli` (unfree) | `CURSOR_API_KEY` | `api2.cursor.sh` | — | — |
| Qwen Code 0.23.4 | [devenv-qwen-sample](../samples/devenv-qwen-sample/) | `qwen-code` | `OPENAI_API_KEY` | `dashscope.aliyuncs.com` | `api.openai.com`, `…rum.aliyuncs.com` | `--auth-type openai` |
| Crush 0.96.1 | [devenv-crush-sample](../samples/devenv-crush-sample/) | `crush` (unfree: FSL) | `ANTHROPIC_API_KEY` | `api.anthropic.com` | `api.github.com`, `catwalk.charm.land`, `data.charm.land`, `hyper.charm.land` | — |

"Refused, harmlessly" is what the proxy turned away while the agent still
reached its API: telemetry, update checks, model catalogues. Allow any of
them deliberately if you want what they do; none was needed for a request.

One of those refusals prints a misleading error, worth knowing before reading
it as a sandbox failure:

- **Qwen Code** reports `Value of "this" must be of DOMException` when its
  API host is refused. `--auth-type openai` defaults to Alibaba's DashScope,
  not OpenAI, which is the host to allow.

The "Needs" column is the agent's own configuration, the same on the host:
Goose wants a system keyring that a sandbox does not have, Antigravity uses
its key only once a setting asks for API-key mode, and Copilot rejects a
classic `ghp_` token locally.

**Antigravity is the one agent that needs a devcroft key beyond the usual.**
It starts an embedded language server on ports the kernel picks and connects
to them, so it needs `network.loopback = "any"`: any port on the sandbox's
*own* loopback, inside its route-less namespace (`allow-loopback-ephemeral-ports`).
macOS refuses that key, since its sandboxes share the host's loopback, so
`agy` does not run in a devcroft sandbox there. A flag for the language
server's ports would make the key unnecessary; none exists in agy 1.4.1,
1.5.6 or 1.6.3 (measured 2026-12-23 through `agent run`, where the bind on
`127.0.0.1:0` was refused). It replaced Gemini CLI in this matrix on
2026-11-14.

## Whose endpoint can be moved

This matters for brokering a credential at the proxy (`add-agent-workload`):
the sandbox would hold a placeholder, and the proxy would put in the real
key. That needs the agent to send its API traffic somewhere devcroft
chooses, in plain HTTP, so the proxy can see the header it must rewrite.

**All eleven can be moved.** Measured 2026-11-15 (Antigravity 2026-11-14),
same versions as the matrix, each agent outside any sandbox with a dummy key.
Its proxy variables pointed at a closed port, so a request the setting did
not move failed instead of leaving. The endpoint was a local listener that
logged each request and answered `401`.

| Agent | Moved by | First request it sent | Key travels in |
|---|---|---|---|
| Claude Code | `ANTHROPIC_BASE_URL` | `POST /v1/messages?beta=true` | `x-api-key` |
| Codex | config `openai_base_url` (`-c openai_base_url=…`) or a custom provider's `base_url`; **not** `OPENAI_BASE_URL` | `GET /v1/responses` (WebSocket upgrade), then `POST /v1/responses` | `Authorization: Bearer` |
| Antigravity | `GOOGLE_GEMINI_BASE_URL` | `POST /v1beta/models/…:streamGenerateContent` | `X-Goog-Api-Key` |
| OpenCode | `OPENAI_BASE_URL` (for its OpenAI provider) | `POST /v1/responses` | `Authorization: Bearer` |
| Copilot CLI | `COPILOT_API_URL` | `POST /mcp/readonly`, `GET /models` | `Authorization: Bearer` |
| Aider | `OPENAI_API_BASE` | `POST /v1/chat/completions` | `Authorization: Bearer` |
| Goose | `OPENAI_HOST` | `GET /v1/models`, `POST /v1/chat/completions` | `Authorization: Bearer` |
| Amp | `AMP_URL` | `POST /api/internal?getUserInfo` | `Authorization: Bearer` |
| Cursor | `CURSOR_API_ENDPOINT` or `--endpoint` | `POST /auth/exchange_user_api_key` | `Authorization: Bearer` |
| Qwen Code | `OPENAI_BASE_URL` | `POST /v1/chat/completions` | `Authorization: Bearer` |
| Crush | `ANTHROPIC_API_ENDPOINT`; **not** `ANTHROPIC_BASE_URL` | `POST /v1/messages` | `X-Api-Key` |

What the table does not show, and a broker has to handle:

- **Cursor exchanges its key.** The first call trades the key for a session
  token, and later calls carry that token. A broker that swaps the key only
  at the exchange leaves a working credential inside the sandbox, so for
  Cursor brokering protects the long-lived key, not access itself. Cursor
  also ignores `NO_PROXY`. With a proxy set, it sent even a loopback
  endpoint as a `CONNECT` tunnel, so the proxy sees a tunnel and not the
  header.
- **Codex tries a WebSocket first** and falls back to `POST` when that
  fails. A broker either handles the upgrade or relies on the fallback,
  which costs a few retries per session.
- **Amp's endpoint is its own service**, not a model API. Moving it works,
  but the upstream a broker forwards to is `ampcode.com`, and the key is an
  Amp account key.
- **Copilot sends its MCP calls to the same host**, with the same token. A
  broker for its model traffic covers those too.
- Two agents read a variable other than the one their SDK's convention
  suggests (Codex, Crush). The obvious variable was silently ignored and the
  request went to the vendor. Anyone configuring a broker should check the
  listener, not the agent's exit status.

**And every one will speak plain HTTP to the proxy**, which is what a broker
needs to read the header. With the endpoint set to an `http://` name and its
proxy variables pointing at a logging listener, nine of the agents sent an
absolute-URI request (`POST http://<host>/v1/…`, key header in clear). Qwen
Code and Cursor opened `CONNECT <host>:80` instead, and inside the tunnel
sent plain HTTP/1.1, key header included. Codex sends its WebSocket upgrade
the same way. The design that follows from this is in `add-agent-workload`,
design.md Decision 6.

Not measured: whether each agent sends *all* its traffic to the moved
endpoint. The proxy refused some other hosts along the way, such as
telemetry and update checks, as in the matrix above. Those still go out
through the allowlist, and none carries the model key.

## Brokering the key

A brokered key never enters the sandbox. You declare it in your own
configuration (`~/.config/devcroft/config.toml`), not the project's. At `up`
devcroft reads the real value from your shell and hands it to the egress
proxy alone. The sandbox gets two variables: a placeholder under the key's own
name, and the proxy's endpoint for that host under the agent's endpoint
variable. The proxy swaps the placeholder for the real value in the declared
header and sends the request on to `https://<host>`.

```toml
[[credentials.broker]]
host = "api.anthropic.com"        # must also be in the project's network.allow
header = "x-api-key"
env = "ANTHROPIC_API_KEY"         # real value read here at up; placeholder inside
endpoint_env = "ANTHROPIC_BASE_URL"
placeholder = "sk-ant-api03-{}"   # optional: a shape for clients that check one
```

The endpoint is `http://127.0.0.1:<port>/broker<n>`, a path on the proxy's
own port. That has a consequence worth knowing before it surprises you:
**the host is then reachable only through that endpoint.** The proxy refuses
a direct `CONNECT` to it, so anything that ignores the endpoint variable is
refused rather than sent the key. `up` says so on every run, and
`policy --render` lists each brokered host with origin `credential:broker`.

`up` refuses, at layer `config`, rather than fall back to handing over the
value. It refuses a host missing from `network.allow`, a value missing from
your shell, `network.default = "allow"` (where traffic need not pass the
proxy), and a variable that the manifest or `[credentials] env` also sets.

| Agent | `host` | `header` | `env` | `endpoint_env` | Through a route |
|---|---|---|---|---|---|
| Claude Code | `api.anthropic.com` | `x-api-key` | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` | **in devcroft, end to end**, isolated and not |
| Codex | `api.openai.com` | `Authorization` | `CODEX_API_KEY` | any name, read by a flag (below) | `nono-proxy` alone |
| Antigravity | `generativelanguage.googleapis.com` | `x-goog-api-key` | `GEMINI_API_KEY` | `GOOGLE_GEMINI_BASE_URL` | `nono-proxy` alone |
| OpenCode | the provider's host | `Authorization` | `OPENAI_API_KEY` | `OPENAI_BASE_URL` | `nono-proxy` alone |
| Qwen Code | `dashscope.aliyuncs.com` | `Authorization` | `OPENAI_API_KEY` | `OPENAI_BASE_URL` | `nono-proxy` alone |
| Copilot CLI | not settled (below) | `Authorization` | `COPILOT_GITHUB_TOKEN` | `COPILOT_API_URL` | no |
| Aider | `api.openai.com` | `Authorization` | `OPENAI_API_KEY` | `OPENAI_API_BASE` | no |
| Goose | `api.openai.com` | `Authorization` | `OPENAI_API_KEY` | `OPENAI_HOST` | no |
| Amp | `ampcode.com` | `Authorization` | `AMP_API_KEY` | `AMP_URL` | no |
| Crush | `api.anthropic.com` | `x-api-key` | `ANTHROPIC_API_KEY` | `ANTHROPIC_API_ENDPOINT` | no |
| Cursor | **not brokerable** | | | | refused (below) |

"Through a route" says how far each row has been tested:

- **In devcroft, end to end**: Claude Code ran inside a real sandbox with a
  dummy key, against a local TLS server standing in for the API
  (`tests/broker_claude.rs`). The server got the real key, and the
  sandbox's environment and the proxy log never held it.
- **`nono-proxy` alone**: the same proxy library, in a harness outside
  devcroft (2026-11-15). The real value reached the upstream.
- **No**: the agent was measured sending the same request form to a plain
  listener ([above](#whose-endpoint-can-be-moved)), never through a route.

For `Authorization`, the proxy injects `Bearer <value>`, and every other
header gets the bare value.

Per agent:

- **Codex** takes its endpoint from config, not a variable, so pick any free
  name for `endpoint_env` and pass it as a flag:
  `codex -c openai_base_url="$CODEX_BASE_URL" exec …`. Its WebSocket attempt
  is refused and it falls back to `POST`, which a route serves. That's
  enough for `codex exec`, which reads `CODEX_API_KEY`. The interactive TUI
  doesn't read that variable for the built-in `openai` provider: it opens a
  sign-in screen instead. The embedded recipe therefore selects a custom
  provider with `base_url` set to the broker, `env_key = "CODEX_API_KEY"`,
  `wire_api = "responses"` and `supports_websockets = false`. The TUI then
  starts without a sign-in, and no WebSocket attempt is made (measured
  2026-12-22, macOS 27.3).
- **Copilot** rejects a classic `ghp_` token locally, so give it
  `placeholder = "github_pat_{}"`. Which upstream `COPILOT_API_URL` replaces
  is not settled. Copilot reaches both `api.github.com` and
  `api.githubcopilot.com`, and a route forwards to one host.
- **Cursor cannot be brokered.** It ignores `NO_PROXY`, so it sends even a
  loopback endpoint as `CONNECT 127.0.0.1:<port>`, and the proxy refuses a
  tunnel to itself (measured). It would be weak even if it worked: Cursor
  trades the key for a session token on its first call, and that token
  comes back into the sandbox. Use `[credentials] env` for it, and read the
  threat model's "custody" section first.
- **The endpoint is a root.** Whatever path the agent appends is sent to
  `https://<host>` unchanged. Some OpenAI-convention clients expect their base
  URL to end in `/v1`. Whether each of those adds it itself is measured only
  where the table says so.

## What devcroft had to fix

The first run had two of eleven working. Three things in devcroft, not in the
agents, stopped the rest, and each is fixed:

- **No CA bundle.** devenv's environment names none, `/etc/ssl` is not in the
  view, and everything that reads the system store failed TLS: Go (Crush),
  rustls (Codex), reqwest (Goose, which could not build a client at all).
  Node, Bun and Python's certifi bring their own, which is why this hid.
  devcroft now grants the host's system bundle (`trust-store` in `policy
  --render`) and sets `SSL_CERT_FILE` when the environment names nothing.
- **The proxy's token in the URL.** The proxy URL carried a per-session token
  as userinfo, on the reasoning that every HTTP client sends it. Five did
  not: Gemini CLI (since replaced by Antigravity), Qwen and Cursor sent no credentials (407), and OpenCode and
  Amp, built on Bun, read `<token>@127.0.0.1` as a host name. An isolated
  sandbox now gets a plain `http://127.0.0.1:<port>`; its traffic reaches the
  proxy only through the unix socket, whose bridge presents the token, so the
  check is unchanged and the socket's 0700 directory is its boundary.
- **`/proc`.** Claude Code is a Bun binary that aborts in milliseconds without
  `/proc/self/maps` and friends. A sandbox with a PID namespace of its own is
  granted `/proc` (`pid-namespace`); see
  [known-gaps.md](known-gaps.md) for a host that cannot give one.
- **macOS: ICU data and `/tmp`.** Claude Code 2.1.293 needs two things a
  macOS sandbox doesn't give it by default (measured 2026-12-13, macOS
  15.8.3, nixpkgs `claude-code`):
  - **ICU data.** On macOS, Bun links the system ICU, so `claude -p` throws
    `Failed to format a number` without `/usr/share/icu`. That is the data
    opencode's recipe names as `system_data = ["icu"]`.
  - **A temp directory.** Claude Code writes `/tmp/claude-<uid>` unless
    `CLAUDE_CODE_TMPDIR` names another directory. A macOS sandbox's temp is
    private, so the `mkdir` fails with `EPERM`. Setting
    `CLAUDE_CODE_TMPDIR="$TMPDIR"` in the session fixes it.

  `tests/broker_claude.rs` supplies both. `devenv-claude-sample` exports
  the temp variable from its `enterShell`, but a Claude Code started from a
  provider closure gets no ICU data, so the sample still aborts on macOS
  ([below](#macos)). The `claude-code` recipe (2.1.332) declares both:
  `system_data = ["icu"]` and `temp_env = ["CLAUDE_CODE_TMPDIR"]`, which the
  keeper points at the session's `TMPDIR`. Through `agent run` from a user
  copy of it, `claude -p` reached `api.anthropic.com` through the broker on
  macOS (2026-12-13). Its macOS 27.3 qualification row
  (`agents/qualification-record.toml`) passes every probe, the live Anthropic
  API run included, so `up` accepts the embedded recipe on `macos-arm64` with
  `api-key` (2026-12-22); the 15.8.3 row stays unqualified on
  `osc7501-transport`. The recipe sets
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = "1"`: without it, each
  `claude -p` also opened direct `CONNECT`s to `api.anthropic.com`, which the
  proxy refuses for a brokered host. For the edit probe, `fake-llm` now speaks
  Anthropic Messages: through `agent run` from a user copy with the broker
  pointed at it, `claude -p --allowedTools Write,Bash` created
  `src/hello.txt` with its Write tool and checked it with `grep` from its
  Bash tool, over three streamed turns that each carried the host key the
  broker added. The recipe also declares `shell_env = ["CLAUDE_CODE_SHELL"]`,
  because Claude Code runs commands only with a `bash` or `zsh`: `up` sets it to
  the project's `bash`, or refuses the agent where there is none
  ([known gap](known-gaps.md#on-macos-absolute-paths-are-redirected-and-some-programs-lose-the-redirect)).
  For the interactive TUI, the recipe declares `[launch.home_json]`
  (`.claude.json#/hasCompletedOnboarding = true`) and the broker's
  `approve_placeholder`, so `up` skips the first-start check that the proxy
  refuses and approves the placeholder key
  ([known gap](known-gaps.md#claude-codes-first-interactive-start-failed-behind-the-broker--fixed)).
  Claude Code 2.1.332 ends each request's `messages` with a
  `system` message, which `fake-llm` skips when it matches a turn.

  The recipe also declares `macos_signature = "adhoc"`: Anthropic signs
  2.1.332 with the hardened runtime and without the entitlement that keeps
  `DYLD_*`, so devcroft re-signs it after the digest verifies
  (`add-agent-adhoc-resign`, [known gap](known-gaps.md#on-macos-absolute-paths-are-redirected-and-some-programs-lose-the-redirect)).
  `agent list` marks it, and `up`, `agent install` and `agent run` print one
  line saying so. Measured on
  2026-12-13 through `agent run` from a user copy, with an MCP server
  `/bin/sh -c 'touch "$HOME/sh-ran"'` that `claude mcp list` starts without
  a shell: re-signed, the redirect library logged the agent's `/bin/sh`, and
  the sandbox's shell ran `touch`. The same copy without the field, on the
  vendor's signature, failed with `EPERM: operation not permitted,
  posix_spawn '/bin/sh'`. The re-signed agent also ran
  `/bin/sh -c security find-generic-password … "Claude Code-credentials"` at
  start; `security` isn't in the sandbox, and the request still went to the
  broker (401 for the dummy key). Since the library now loads in the agent,
  `DEVCROFT_LOG_EXECS` records Claude Code's own execs in `run/exec.log` too;
  on the vendor's signature the library isn't in the agent to record them.

Earlier, from the same measurement: devcroft's resolved shell is now `SHELL`
and the last entry on `PATH`, since agents and npm look for `sh` by name.

## When the policy refuses

A refused tool call reaches the agent as the kernel's bare error, and a path
the sandbox hides reads as plain "no such file or directory". The likely
inference is wrong: the file does not exist, or the task needs `sudo`.

For Claude Code, `devcroft init --agent claude-code` writes a hook, to be
committed with the project, for its `PostToolUseFailure` event. When a failed call names a path or
host that the sandbox's policy refuses, it tells the agent so, names
what the sandbox grants, and says that the user changes the policy with
`up --recreate`. The policy decides, not the message: a missing file inside
the grants, or any other failure, gets nothing added. Outside a sandbox the
script does nothing.

The other ten agents have no hook yet. Each has its own hook system, so this
is wiring per agent, not one mechanism. `devcroft why` works for every agent,
run inside as `$HOME/../devcroft why --path <p> --op read`.

Not measured: Claude Code itself running the hook, which needs a login. The
test feeds the hook the event's documented input, built from errors that the
sandbox itself produced.

## Recording what an agent runs

`add-own-userland` admits `grep`, `sed` or `find` to the base runtime only
against a corpus of what agents actually run, so the corpus is collected, not
recalled. On macOS, bring the sample up with `DEVCROFT_LOG_EXECS` set, use the
agent with a real key on a typical task, then turn the log into a table:

```sh
cd samples/devenv-claude-sample
DEVCROFT_LOG_EXECS=1 devcroft up --recreate --yes
devcroft shell            # run the agent, give it a task, let it use its shell tool
devcroft down
python3 ../../scripts/exec-corpus.py .devcroft/*/run/exec.log
```

The log is `.devcroft/<name>/run/exec.log`. It holds one line per exec any
process with the redirect library makes, logged before the exec happens.
Each line is the path as the caller named it, then the arguments; each command
is logged once, even when its caller searches `PATH` itself. The script prints
each command name with its option tokens (`-E`, `-name`), never the operands,
which are the agent's own file names and patterns. Before you share a log,
read it: arguments are recorded in full, and a token passed as an argument
would be too.

The log records what ran, not what was wanted. Bash searches `PATH` itself,
so a command it cannot find never reaches an exec. A program that drops the
library (an Apple-signed or hardened binary) logs nothing for what it starts.
Linux has no library, so `up` warns there and logs nothing. A command line
longer than 16 KiB is cut, and the line ends in `[truncated]`.

## macOS

The same eleven samples, run on macOS 15.8.3 arm64 (Seatbelt, devenv
provider, the same nixpkgs versions). Its boundary is Seatbelt with no view,
so the Linux fixes above aren't what decides there.

Procedure, per sample, from its directory: `devcroft up --recreate --yes`
with a dummy key in the forwarded variable, `<agent> --version`, the
README's one-prompt command, the proxy's `allow` and `refuse` lines from the
sandbox's `proxy.log`, then `devcroft down`.

| Agent | 2026-12-06, before `fix-macos-agent-baseline` | 2026-12-13, after |
|---|---|---|
| Claude Code 2.1.293 | aborted at once: `TypeError: Failed to format a number` | the same; see below |
| Codex 0.161.0 | `Failed to read requirements file /etc/codex/requirements.toml: Operation not permitted` | 401 from `api.openai.com`; refused `chatgpt.com`, `api.github.com` |
| Antigravity 1.4.1 | refused at `up`: `network.loopback = "any"` is Linux-only | the same |
| OpenCode 1.18.35 | reached the API, refused for the key | 401 from `api.openai.com`; refused `models.opencode.ai`, `registry.npmjs.org` |
| Copilot CLI 1.0.91 | reached the API, refused for the key | 401 from `api.github.com` ("Bad credentials") |
| Aider 0.86.1 | reached the API, refused for the key | 401 from `api.openai.com`; refused `raw.githubusercontent.com` |
| Goose 1.49.0 | reached the API, refused for the key | 401 from `api.openai.com` |
| Amp | reached the API, refused for the key | refused by `ampcode.com` for the key |
| Cursor agent 2026.10.01 | reached the API, refused for the key | refused by `api2.cursor.sh` for the key |
| Qwen Code 0.23.4 | reached the API, refused for the key | 401 from `dashscope.aliyuncs.com`; refused `api.openai.com`, `…rum.aliyuncs.com` |
| Crush 0.96.1 | `open /etc/crush/crush.json: operation not permitted` | 401 from `api.anthropic.com`; refused `api.github.com` and three `charm.land` hosts |

The refused hosts are the Linux matrix's. Three agents stopped on macOS
before sending a request, for three causes:

- **`/etc` read as forbidden** (Codex, Crush), fixed by
  `fix-macos-agent-baseline`. Both read an optional file under `/etc` that
  doesn't exist. `/etc` is a symlink, Seatbelt checks reading it as metadata
  on the link, and nothing granted that, so the open failed with `EPERM`
  where Linux answers `ENOENT`. The macOS baseline now grants metadata on the
  link alone (`filesystem.metadata` in `policy --render`); nothing under
  `/etc` is readable.
- **ICU data** (Claude Code), not fixed for a closure's agent. See
  [above](#what-devcroft-had-to-fix); the `claude-code` recipe's
  `system_data = ["icu"]` grants it.
- **A literal `/tmp` path** (Claude Code), fixed in the sample:
  `devenv-claude-sample` exports `CLAUDE_CODE_TMPDIR="$TMPDIR"`. On
  2026-12-13 the session's `CLAUDE_CODE_TMPDIR` named its `TMPDIR`, and
  `claude -p` stopped on the ICU data, not on `/tmp`. With the ICU data
  granted for the test, it reached the API on 2026-12-06.

One agent-side need: Aider tries `/usr/bin/osascript` (a notification) four
times and is refused (`Operation not permitted`). It carries on, and the
request goes out.

## Not measured

- **A real key.** Every run used a dummy one, so a full conversation, tool
  use and file edits inside the sandbox were not exercised.
- **Logins.** Subscription and OAuth flows (`claude /login`, `codex login`,
  `amp login`, Copilot's device flow) were not tried.
- **Claude Code on macOS through its sample.** It stops on the ICU data
  ([above](#macos)).

## Packaged agents (agent run)

Embedded agent recipes are versioned in [agents/recipes/](../agents/recipes/) and gated by [agents/qualification-record.toml](../agents/qualification-record.toml) (see [the qualification table](#qualification-record) below). User-authored recipes using the same `[auth.<mode>]` schema live in `$XDG_CONFIG_HOME/devcroft/agents/`.

### Recipe, platform, and auth status

- `devcroft up` refuses any embedded recipe/version/platform/launch/auth combination whose row in `agents/qualification-record.toml` has missing, `skipped`, `unknown`, `fail`, or `drift` mandatory probes.
- Current embedded status on `macos-arm64` (`agent run`):
  - `goose 1.63.0`: unmeasured. It was bumped on 2026-12-14 with `scripts/gen-agent-recipes.py --bump`, both artifacts verified against GitHub's asset digests, and it has no row yet, so `up` refuses it. The last measured version, `goose 1.62.0`, was `unqualified`: it passed `artifact-integrity`, `header-abi`, `readonly-object`, `path-unchanged`, `sandbox-exec`, `broker-route` (against Level 4 `fake-llm`), and `workspace-edit-test` (against Level 4 `fake-llm`), while `osc7501-transport` is `skipped` and Level 5 live named-provider qualification + `linux-aarch64` runs are pending.
  - `claude-code 2.1.332`: `qualified` on macOS 27.3 (2026-12-22). Every probe passes, including `broker-route` and `workspace-edit-test` against the live Anthropic API through the broker, and `osc7501-transport` through `agent run`. The gate matches platform, launch path and auth mode, not the macOS version, so this row admits it on every `macos-arm64` host. The recipe declares only `api-key`; Claude's login state (`add-claude-agent-recipe` 2.3) and `linux-aarch64` aren't qualified.
  - `opencode 2.5.1`: `unqualified` — passes `sandbox-exec` since its recipe declares `system_data = ["icu"]` (Bun's `Intl.Segmenter` reads `/usr/share/icu`). Its openai provider ignores `OPENAI_BASE_URL`, so the recipe sets the provider's `baseURL` through `OPENCODE_CONFIG_CONTENT`. `broker-route` hasn't been re-measured through `agent run`, which can't start on macOS: unless its background service was started first on a fixed port, `opencode` starts a private server with `serve --stdio --port 0`, an ephemeral loopback port a macOS sandbox refuses ([known gap](known-gaps.md#networkloopback--any-is-linux-only)). `broker-route`, `workspace-edit-test` and `osc7501-transport` are `skipped`.
  - `codex 0.177.4`: `unqualified`. Its 15.8.3 row (2026-12-14) measured the bare binary, whose Code Mode had no `codex-code-mode-host`; that row's artifact is no longer the recipe's. The recipe now installs the release's package layout (`codex-package-aarch64-apple-darwin.tar.gz`), and `[launch] args` turn off Codex's own sandbox, its analytics, its plugins and its update check. Measured 2026-12-22 on macOS 27.3 through `agent run` against `fake-llm`'s Responses protocol: `codex exec` and a TUI turn each wrote a file through `apply_patch` in Code Mode, and the host saw it. Every request reached `broker0` carrying the host's key, while the sandbox held the placeholder and no `auth.json`. The TUI started without a sign-in because the recipe selects a provider that reads `CODEX_API_KEY` (above). The only refusal was the TUI's announcement-tip fetch from `raw.githubusercontent.com`, which Codex makes at every start and needs no answer. There's no 27.3 row yet: the live OpenAI run is still to do.
  - `crush 1.0.0`: `unqualified`. Measured 2026-12-14 through `agent run` from a user copy with a dummy key: it started re-signed under Seatbelt and sent its model request on `broker0`. `workspace-edit-test` is `skipped`: Crush's run against `fake-llm`'s Anthropic Messages is still to do.
  - `copilot 1.0.125`: `unqualified`. `broker-route` is `fail`: part of its `api.github.com` traffic ignores `COPILOT_API_URL` and is refused as a direct `CONNECT`. It isn't re-signed: as a Node single executable application it aborts once an inserted library loads, so the redirect doesn't reach it ([known gap](known-gaps.md#on-macos-absolute-paths-are-redirected-and-some-programs-lose-the-redirect)).
  - `amp 0.0.1797177637-gd129ff`: `unqualified`. `broker-route` is `fail`: Amp drops `AMP_URL`'s `/broker0` path, so no request reaches the broker ([known gap](known-gaps.md#some-agents-cant-be-brokered-through-a-path-prefixed-endpoint)).
  - `qwen-code 0.29.10`: `unqualified`. The `api-key` recipe bundles Node 24.24.0 and uses OpenAI Chat Completions through the broker, with `gpt-4.1-mini` as its default model. Qwen's npm integrity and Node's published SHA-256 were verified before packaging. Under Seatbelt with mise on macOS 27.3, the request reached OpenAI on `broker0` and got the expected 401 for a dummy key. The proxy refused `models.dev` and Alibaba telemetry. In a checkout under host `/tmp` with private temp enabled, Node's JavaScript `realpath` could not stat the temp ancestor and Qwen reported a busy extension store. The same recipe reached the broker from a checkout outside host `/tmp`.
  - `cursor-agent 2026.12.10-bbb5732`: `unqualified`. The recipe uses Cursor browser login and its file credential store at `.cursor/auth.json` in the sandbox HOME. Processes in the sandbox can read that login. Cursor exchanges API keys for session tokens and sends loopback requests through the proxy even with `NO_PROXY` set, so this mode uses direct vendor egress. Under Seatbelt with mise on macOS 27.3, the version command succeeded and `api2.cursor.sh` rejected a dummy key. Browser login initiation was measured outside the sandbox. Authenticated login and token reuse are still unmeasured.
  - `pi 1.11.0`: unmeasured in the record. It works against `fake-llm` from a user copy ([below](#pi)), but a run against a fake never qualifies a recipe, so it has no row until a live Anthropic run, and `up` refuses the embedded recipe.
  - `fx 0.0.19` (comparator row): `unqualified` — fails `broker-route` because it bypasses `FX_GATEWAY_BASE_URL` with direct `CONNECT ai-gateway.vercel.sh:443`.
  - `linux-aarch64`: no qualifying rows recorded yet.

### pi

[pi](https://pi.dev) 1.11.0 (`earendil-works/pi`) was measured on
2026-12-24, from a hand-written recipe, and again on 2026-12-31, from a user
copy of the embedded one. Both ran on macOS 27.3 arm64 through `agent run`
under Seatbelt against `fake-llm`, with a `pixi` project and an empty
allowlist:

- **Artifact.** Each GitHub release has standalone archives with SHA-256
  digests, so pi needs no Node. The macOS one holds an ad-hoc signed Bun
  binary without the hardened runtime (`minos` 13.0), which needs no
  re-signing.
- **Endpoint.** Only `providers.anthropic.baseUrl` in
  `~/.pi/agent/models.json` moves it, and that value is a literal. pi
  ignores `ANTHROPIC_BASE_URL`: without the file its requests went to
  `api.anthropic.com` and were refused. The broker's address changes at each
  start, so the recipe declares `endpoint_json` and `up` writes the current
  one. After a `down` and `up` the file held the new address, and a provider
  added to it by hand was still there.
- **A `models.json` that `up` can't update** is left as it is, with one
  warning. pi then calls `api.anthropic.com` directly and the proxy refuses
  it (`ERR_PROXY_TUNNEL`).
- **Turns.** `pi -p` and the TUI each completed a turn. `pi -p` wrote a file
  and ran a check with its `bash` tool, and the host saw the file. Every
  request was `POST /v1/messages?beta=true` on `broker0`, carrying the host's
  key in `x-api-key`, while the sandbox held the placeholder. With a dummy
  key, the real API answered 401 through the broker.
- **Folder trust.** On its first interactive start in a project, pi asks
  whether to trust the folder. The recipe leaves that answer to the user.
- **OSC 7501** is native. The TUI queries first, then sent
  `state=idle:app=pi`, `working`, `done` and, at exit, `clear`. The
  folder-trust question sent `state=blocked:app=pi:kind=permission`.
- **Other traffic.** The recipe sets `PI_OFFLINE=1`, and nothing was refused.
  Without it, pi also tried `github.com` and `pi.dev`; both were refused and
  the turn still completed. pi doesn't bundle `fd` and `ripgrep`, and in
  offline mode it warns that it doesn't download them; add them to the
  project if you want them.
- **ACP.** Its documentation describes an RPC mode of its own (`--mode rpc`), not ACP,
  so `agent acp` can't attach an editor to it.
- Not measured: a turn with a live provider, a provider other than
  Anthropic, and Linux.

### OSC 7501 status

- `claude-code 2.1.332` emits OSC 7501 natively. Measured 2026-12-21 on macOS 27.3 arm64, through `agent run` under Seatbelt, with the broker pointed at `fake-llm` and a scripted terminal that answers as herdr-core does:
  - The interactive TUI sends the query `\e]7501;?\a` at start, among its other terminal probes. With a reply, the terminal received `state=idle:app=claude-code`, then `working` and `done` around a turn that ran a Bash tool call, then `state=clear` at exit, each unchanged.
  - With a terminal that never replies, the terminal received only the query, and the turn still completed (`OSC-05`).
  - `claude -p` emits no OSC 7501.
  - Not measured: how `hc ls` shows these states, and Linux.
- `codex 0.177.4` emits OSC 7501 natively in its TUI, without querying first: it reports whenever its stdout is a terminal that isn't an old VTE. Measured 2026-12-22 on macOS 27.3 arm64, through `agent run` under Seatbelt against `fake-llm`, with a scripted terminal that answered nothing: the terminal received `state=idle:app=codex`, then `working` and `done` around a turn that edited a file, `idle` again, and `state=clear` at exit, each unchanged. Not measured: `codex exec`, `hc ls`, and Linux.
- Not measured with any other packaged agent. Earlier versions of this page said `osc7501_native = false` for `goose 1.62.0` and `opencode 2.5.1`, but no run backed it: opencode didn't start under Seatbelt then, and goose's row recorded the probe as `skipped`.
- Transport cases `T01`–`T10` and `T12` pass across `devcroft shell`, `ssh`, and `devcroft agent run` (tested via `tests/osc7501_transport.rs` and `tests/agent_osc7501.rs`). On Linux aarch64 (2026-12-11, Landlock ABI 10), `agent_osc7501` passed 7 of 7 and `osc7501_transport` 10 of 10, with nothing skipped.
- Per `OSC-05`, devcroft forwards OSC 7501 frames unchanged and never fabricates a query reply, identity, or state on behalf of a silent or exiting packaged agent.
- Live `hc ls`, measured 2026-12-11 on Linux aarch64 (kernel 7.2.12 under OrbStack, Landlock ABI 10, herdr-core `hc` 0.1.23, `nix` provider, `network.default = "deny"`). The emitter was a probe, not a real agent:
  - Through `devcroft shell`, and through `devcroft agent run` with a user recipe (`osc-probe`), the probe's query `\e]7501;?\e\\` got hc's 80-byte reply `\e]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\e\\` with no Enter pressed. `hc ls` showed `working` (turn 0), then `done` (turn 1), then `finished` (exit 0).
  - A `state=blocked:kind=permission` report sent between `working` and `done` left the status at `working` in `hc ls`. devcroft relays reports unchanged (`T04`, `T05`), so this is how hc 0.1.23 displays the report.
  - `OSC-05`: a binary that emits no OSC 7501, run through `agent run`, appeared only as `{"agent": "env", "state": "finished", "exit_code": 0}`, during the run and after it. devcroft added no identity or state.
  - `fx 0.0.19` (`fx-linux-aarch64.tar.gz`) negotiated natively through `devcroft shell` and was listed as `fx … idle`. No model turn ran. `fx` ignores `FX_GATEWAY_BASE_URL` (the `broker-route` failure above), so `fake-llm` can't drive it. A real agent's state transition in `hc ls` is still unmeasured; Claude Code's was measured on macOS with a scripted terminal (above) (`support-osc7501-terminal` task 2.3).

### Shared-sandbox custody and retained state

- In shared mode (Mode 1), the agent runs inside the project sandbox and shares `HOME` (`agent:<recipe>` read-write grant in `policy --render`), filesystem/network rules, and credential routes with project processes. It protects against accidents, not hostile code.
- `Meta.mode1_recipes` records every recipe run in shared mode and its relative `state_paths` across `down`, `up`, `up --recreate`, `--no-agent`, and recipe switches until `rm`.
- After `--no-agent` or switching recipes, `up` reports every recorded state path still present in sandbox `HOME`, because project commands can still read it.

### Install, upgrade, and recovery commands

```sh
devcroft agent list                                           # recipes, platforms, auth modes, qualification, pins
devcroft agent install <recipe> [--version <v>]               # download, verify ABI/SHA-256, and pin in store
devcroft agent uninstall <recipe> [--version <v>]             # unpin and sweep unreferenced objects
devcroft agent run [<recipe>] [--sandbox <name>]              # attach interactive agent PTY (auto-up / materialize)
devcroft agent acp [<recipe>] [--sandbox <name>]              # relay an editor's ACP client to a running sandbox; starts nothing
devcroft agent acp --print-config [zed]                       # the editor entry that runs it, by absolute path

devcroft up [--recreate] --agent <recipe> [--agent-auth <m>]  # select recipe and auth mode
devcroft up --recreate --agent-upgrade                        # adopt updated release recipe for recorded selection
devcroft up --recreate --agent-auth <m> --drop-auth-state [--yes]  # drop declared old-mode auth state and switch
devcroft up --recreate --no-agent                             # opt out while retaining Meta.mode1_recipes audit
devcroft up --recreate --agent-from-config                    # re-adopt [agent] from ~/.config/devcroft/config.toml
```

### Editors (ACP)

`agent acp` connects an editor's ACP client to the recorded agent's ACP
entrypoint in a sandbox that is already running. Bring the sandbox up from a
terminal first (`devcroft up --agent <recipe>` or `devcroft agent run`): the
key reaches the broker then, so the editor needs none in its environment.
`agent acp` refuses at once, on `stderr` and with the command to run, when
the sandbox is down, being prepared, records another recipe or none, or the
recipe has no ACP entrypoint; it never starts, downloads or recreates
anything. `stdout` carries the agent's bytes and nothing of devcroft's.

`agent acp --print-config` prints a Zed `agent_servers` entry that runs
devcroft by absolute path and names the sandbox (`--sandbox <name>`), for
`~/.config/zed/settings.json`. Zed hasn't been qualified with it yet.

Measured 2026-12-23 on macOS 27.3 (Seatbelt), with goose 1.63.0 from a user
copy of its recipe: `initialize` was answered in 1.19 s, and after the
client's EOF goose exited and no session was left. When the client closes
`stdin` and the agent keeps running, `agent acp` ends the session after 3 s,
and the keeper ends its process group. A process that left that group
(`setsid`, a double fork) isn't covered, and whether `down` ends one on
macOS hasn't been measured.

## Qualification record

Recipe support published by `agent list`, `doctor`, and CI release gates comes
from [agents/qualification-record.toml](../agents/qualification-record.toml).

<!-- qualification-record:start -->
| Recipe | Version | Artifact digest | devcroft | Backend | Platform | Launch | Auth | Verdict | Non-passing probes |
|---|---|---|---|---|---|---|---|---|---|
| opencode | 2.5.1 | `sha256:f24bb` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe broker-route has status skipped; mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| fx | 0.0.19 | `sha256:851a5` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe broker-route has status fail; mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| claude-code | 2.1.332 | `sha256:5b821` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe osc7501-transport has status skipped |
| claude-code | 2.1.332 | `sha256:5b821` | 0.0.1 | seatbelt macos-27.3 | macos-arm64 | `agent run` | `api-key` | qualified | — |
| codex | 0.177.4 | `sha256:3e43e` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| crush | 1.0.0 | `sha256:02864` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| copilot | 1.0.125 | `sha256:9a516` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe broker-route has status fail; mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| amp | 0.0.1797177637-gd129ff | `sha256:c9fa6` | 0.0.1 | seatbelt macos-15.8.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe broker-route has status fail; mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| qwen-code | 0.29.10 | `sha256:4d8f7` | 0.0.1 | seatbelt macos-27.3 | macos-arm64 | `agent run` | `api-key` | unqualified | mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
| cursor-agent | 2026.12.10-bbb5732 | `sha256:cf50f` | 0.0.1 | seatbelt macos-27.3 | macos-arm64 | `agent run` | `login` | unqualified | mandatory probe broker-route has status fail; mandatory probe workspace-edit-test has status skipped; mandatory probe osc7501-transport has status skipped |
<!-- qualification-record:end -->

