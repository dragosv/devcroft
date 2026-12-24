## Context

Use the first packaged agent’s native ACP endpoint. The editor starts a host process and expects a clean JSON-RPC stream. A project’s provider can take minutes to prepare, longer than any editor waits for `initialize`.

## Decisions

**Attach only.** `agent acp` connects to a sandbox that is already up, and never starts, recreates or downloads anything. The user brings the sandbox up from a terminal with `devcroft agent run <recipe>` or `devcroft up --agent <recipe>`. When the sandbox is down, or its lifecycle lock is held by an `up` in progress, `agent acp` fails at once on `stderr` with the exact command (`up`, or `status` while preparation runs) and starts nothing. There is no deadline, no background `up`, no failure marker and no retry protocol. Those belong to a later auto-start change, which must define preparation per generation (`Idle → Preparing{generation} → Ready | Failed`), not as one global marker.

A sandbox counts as up only when its keeper answers for the generation recorded in `Meta`. An accepted connection on its socket does not count, because the listener exists before the keeper restricts itself and admits sessions.

Share target discovery, recorded selection, `recipe_digest` staleness, keeper-version checks and `cd <quoted project_root> && up [--name <n>]` remediation commands with `agent run`. A running sandbox uses its recorded recipe even when its `recipe_digest` is stale, with one `stderr` line naming `up --recreate --agent-upgrade`. The object of a running sandbox is referenced by its `Meta`, so a sweep cannot remove it while the sandbox exists.

For GUI launch, print an absolute executable path and one measured editor configuration. Because `agent acp` never runs `up`, the editor needs no credential in its environment: the key reached the broker when the user ran `up`. The credential command `up` can use instead of an exported key is specified in `add-agent-packages`, and `agent acp` never runs it.

Spawn with `pty: None` and apply the recipe’s launch restrictions. Relay requests and replies as bytes. Send diagnostics to `stderr`. Forward EOF, allow a grace period and then end the session’s process group. A descendant that left the group (`setsid`, double fork) is not covered. On Linux the sandbox’s PID namespace ends it at `down`; elsewhere, whether `down` ends it is measured per backend and published, never assumed. The qualification records whether the qualified harness does that. Request cancellation travels to the agent as an ordinary protocol message.

### As implemented (2026-12-23)

- **Running.** `lifecycle::liveness` answers `Preparing` while another process holds the sandbox's lifecycle lock (probed with a non-blocking shared `flock`, never creating the file), `Down` without a keeper whose pidfile still names the same process (pid and start time), and `Running` only when that keeper answers a `Query`, which it does from its accept loop, after it restricted itself and ran the hooks. A socket that accepts and doesn't answer is `Preparing`. `Meta` records no keeper generation of its own; the pidfile's process identity is what ties the answer to this sandbox's keeper.
- **Entrypoint.** The ACP entrypoint runs exactly as `entrypoints.acp` declares it, with the recipe's launch environment and reserved-variable removal. `[launch] args` and the broker's `endpoint_args` belong to the interactive entrypoint, which may be a different program; a recipe whose broker needs `endpoint_args` is refused for ACP rather than started without its endpoint.
- **End of a session.** After the client's EOF, `agent acp` waits `ACP_EOF_GRACE` (3 s) for the agent to exit, then closes the connection, and the keeper ends the session's process group as for any client that went away (SIGTERM, then SIGKILL after 2 s). `agent acp` then exits `128 + SIGTERM`. A client that dies closes the connection at once, with the same result. Still open: members of the group that outlive an agent that exited by itself, since the keeper stops tracking the group when the leader exits.
- **Editor.** `--print-config` prints a Zed `agent_servers` entry (`type = "custom"`, the absolute path of `devcroft`, `agent acp <recipe> --sandbox <name>`). Zed's documentation doesn't say which directory it starts an agent in, so the entry names the sandbox instead of relying on it. Help goes to `stderr`, because `stdout` is the editor's stream.

## Evidence

The evidence comes in three layers, and each proves something the others cannot:

1. **ACP protocol.** Testy (`agent-client-protocol-test`) at a pinned revision is the positive ACP peer for protocol cases: initialize, sessions, prompt, cancel and disconnect. It is a git dev-dependency, because the crate is not published. Verify that `cargo package` drops it.
2. **Effects in the OS.** Testy is not an oracle for authentication or for “denied means no effect”. Those assertions come from `devcroft-test-agent` and OS probes that observe the effect directly.
3. **The real harness.** Keep one sanitized ACP transcript from the qualified recipe, to catch where the real harness differs from the generic peer.

An `initialize` proves the transport, never authentication or model access.

Start one editor from the OS GUI with minimal `PATH` and no exported key, against a sandbox brought up from a terminal. Candidate clients take a literal argument vector with no shell, such as T3 Code’s local ACP command or Zed’s agent servers. Verify:

- warm `initialize` time against the editor’s timeout;
- immediate actionable refusal on a down, preparing, nested or ambiguous checkout;
- an edit followed by a project test;
- two worktrees with a session each;
- a policy denial that holds when the client approves the call or runs the harness without its own prompts. Record editor version, working directory, initialize time and disconnect behavior. `T11` from the [terminal transport cases](../support-osc7501-terminal/design.md) belongs here: the ACP `stdout` carries no devcroft output and no OSC sequence.
