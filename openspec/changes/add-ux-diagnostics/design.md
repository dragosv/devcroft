## Context

`validate-before-recreate` and `add-manifest-approval` established pre-teardown preflight, auto-up parity, and manifest admission. Building user-facing diagnostics and planning on top of those contracts requires keeping read-only inspection strictly separate from state mutation, separating what is declared from what is recorded and what is observed live, and never exposing internal runtime secrets such as `Meta.proxy_token`.

## Decisions

### D1: Tunnel hint matches OpenSSH directly
`devcroft ssh` accepts only `[--no-up] [name]`. Both `up` messages that explain how to reach a port inside a sandbox's own network namespace emit `ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft`, matching `ssh-config`'s `<name>.devcroft` host alias.

### D2: Bounded log reading and verified per-service attribution
Reading log files into memory is capped at `MAX_LOG_READ_BYTES` (4 MiB) per file via seek-from-end, discarding any leading partial line when the seek offset is non-zero so output starts on a complete line boundary. When truncation occurs, raw piped bytes stay unmodified and the CLI prints one truncation note to stderr.

`devcroft logs --service <service>` validates `<service>` against the sandbox's `Meta.declared_services` (refusing unknown names at layer `config`, exit 2), reads only `services.log` (never falling back to keeper logs), and matches lines strictly by verified process-compose attribution formats after stripping optional ANSI SGR prefixes for matching only:
- `<service><spaces>| ` at line start or immediately after a process-compose timestamp;
- `[<service>] ` at line start or immediately after a timestamp;
- whitespace-delimited logfmt token `process=<service>` or `process="<service>"`.

Substring occurrences of the service name inside another service's message body are never attributed to `<service>`. TTY output still escapes C0/C1 control sequences; piped output preserves raw bytes.

### D3: Pure `init` generator shared by `init` and `init --print`
`init` builds an `InitPlan` purely (project root inspection, provider selection, name disambiguation, advisory notes, and optional `--agent claude-code` settings validation) before touching the filesystem. `init --print` prints the exact `devcroft.toml` bytes to stdout and advisory notes to stderr without writing `devcroft.toml`, `.gitignore`, or `.claude/` files, and succeeds even when `devcroft.toml` already exists. Standard `init` writes the exact same `InitPlan` payload, guaranteeing byte-for-byte parity between preview and actual output.

### D4: Static, read-only `up --plan`
`lifecycle::plan_up` is a separate read-only planner, not `up` stopped partway:
- It never calls any provider binary, never runs hooks, never executes `broker.command` credential commands, never acquires lifecycle locks or artifact leases, never sweeps stores, never mutates trust records (it uses `trust::admit_read_only`), and never binds sockets or allocates ports.
- It classifies the planned action into exactly one of: `create`, `start_existing`, `reuse_healthy`, `recover_stale`, `recreate`, or `refuse`.
- It separates output into `declared` (current manifest + CLI/user config after read-only admission), `recorded` (existing `Meta` + live keeper health, if present), and `unknown_until_resolution` (provider services, store grants, port allocations, activation hooks, cache/download work, and unexecuted command-backed brokers or candidate agent brokers).
- Candidate agent brokers are explicitly labeled unverified in static plan mode.
- Static refusals (baseline-denied root, invalid locale, root mismatch on sandbox name, attach denial on modified trusted manifest, untrusted checkout with an evaluator/dynamic-URL/unqualified provider, missing env-backed credentials, invalid broker config, unqualified embedded agent recipe, or unsupported `expose` on a trusted checkout) produce `action: refuse` with layer-tagged reasons and exit with the matching error-contract code (`2` for `config`, `4` for `backend`).
- `up --plan --recreate` is non-destructive and does not require `--yes`, noting instead that executing `--recreate` non-interactively will require `--yes`.

### D5: Versioned `status --json` DTO shared with text output
`lifecycle::status_view` builds a single public `StatusView` (`schema_version: 1`) used by both `status --json` and human text rendering:
- `desired`: current on-disk manifest state (`present` | `missing` | `invalid`), with path, SHA-256, provider, guarantee tier, native mode, and host degraded capabilities when present. When queried by explicit sandbox name (`devcroft status <name>` or `--sandbox <name>`), a moved project root or missing/invalid manifest still returns `recorded` and `observed` state with `desired.state` set to `missing` or `invalid` instead of failing.
- `recorded`: strictly whitelisted fields from `Meta` (`state`: `present` | `absent` | `unreadable`), explicitly excluding `proxy_token` and all secret values. New generations record `Meta.provider` (`#[serde(default)]`); legacy `Meta` records without `provider` serialize `recorded.provider = null` and are never backfilled from `desired`.
- `observed`: live probes with bounded timeouts (`KEEPER_QUERY_TIMEOUT = 2s` on the keeper control socket; existing 5s deadline on the service supervisor socket). Keeper health uses stable codes (`not_running`, `stale`, `healthy`, `unknown`), distinguishing probe timeout/error (`unknown`) from absence (`not_running`). Environment drift, manifest drift, services, attention, tools drift, agent drift, and artifact pins each distinguish `unknown` from absent or fresh.
- `status --json` writes exactly one JSON document to stdout; warnings and errors go only to stderr.
