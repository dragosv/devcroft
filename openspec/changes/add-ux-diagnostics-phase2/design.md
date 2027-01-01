## Context

Building on `add-ux-diagnostics` (shared `StatusView`, static `up --plan`, pure `init --print`), this change adds read-only diagnostics that compare recorded vs desired state, preview SSH config edits safely, and suggest valid next actions without hiding destructive transitions.

## Decisions

### D1: Pure `ssh-config` planning, strict marker validation, and atomic writes
`ssh::plan_managed_section(path, identity_file)` reads `path` with explicit error discrimination:
- `NotFound` means the file would be created fresh.
- Any other read error (permission denied, directory, invalid UTF-8) returns `SshConfigError::Unreadable` — never treated as an empty file.
- Marker validation requires either `(0 begin, 0 end)` or `(1 begin, 1 end)` with `begin < end`. Unmatched, inverted, or duplicated markers return `SshConfigError::Ambiguous` (config error, exit 2).
- `devcroft ssh-config --diff` never calls `ensure_client_keypair()`, computes the expected client key path read-only, runs `plan_managed_section`, prints a unified diff (or `no changes`), and writes nothing.
- `devcroft ssh-config --write` validates `plan_managed_section` before generating keys, then writes the exact `plan.after` bytes via a temporary file in the same directory (`0600` on fresh files, preserving existing permissions otherwise), `sync_all`, and atomic `rename`.

### D2: Target-valid, safety-labeled `status --next`
`lifecycle::recommend_next_steps(&StatusView)` computes ordered `NextStep { command, reason, safety }` items using only `StatusView`:
- Every emitted command is a real, existing `devcroft` command valid for `view.sandbox` (explicitly naming the sandbox where applicable).
- Safety levels are `read_only`, `non_destructive`, and `destructive_validate_first`.
- Whenever recreation is relevant (stale env, stale tools, provider change, modified trusted manifest), `devcroft up --plan <name> --recreate` (`read_only`) is recommended ahead of `devcroft up <name> --recreate` (`destructive_validate_first`), never presenting an unvalidated recreate as safe.
- When `desired.state != "present"`, `up` and `up --recreate` are never recommended.
- `status --json --next` adds `"next_steps": [...]` to the `schema_version = 1` JSON document while keeping plain `status --json` unchanged when `--next` is omitted.

### D3: `why --env <NAME> --recorded` and `why --exec <CMD>`
- `why --env <NAME> --recorded` inspects the sandbox's recorded `Meta` and verified `PolicyArtifact` (never printing secret or literal values) and reports recorded status and origin (`[credentials] env`, `[[credentials.broker]]`, `network.services.<svc>` port allocation, `[agent] strip_runtime_env`, `agent.launch_env`, `not_applied`, `session_locale`, or `UNKNOWN (recorded)`). Rejects `--provisioning` with `--env` as before.
- `why --exec <CMD>` inspects recorded `Meta.base_runtime` provenance (both by-name `"PATH"` and absolute path lookups, plus recorded `shell`/`agent_shell`) and compiled filesystem policy for absolute paths. It reports calculated provenance (`RESOLVED`, `ABSENT`, `DENIED`, or `UNKNOWN`) and always emits an explicit caveat that actual execution also depends on cwd, per-session `PATH`, permissions, dynamic loader, and overlays.

### D4: Labeled runtime `policy --diff`
`policy::diff_labeled(&recorded_policy, &desired_policy)` compares two explicitly labeled views:
- Header names both views (`--- recorded (generation runtime policy)` vs `+++ desired (current manifest runtime policy after read-only admission)`).
- Rules in `recorded` whose origins are resolved only at `up` (`provider:*`, `runtime:*`, `ca-bundle`, `brew:*`, `agent:*`, `host:*`, `keeper`) are reported in a separate `recorded_only_up_grants` section rather than falsely appearing as removals in the manifest diff.
- Manifest-owned runtime policy differences (filesystem rules, network block/allow/ports/loopback, `not_applied`) are diffed cleanly line-by-line.
- Provisioning allowlist differences (`[provisioning.network] allow`) are compared in their own labeled `provisioning:` section, never mixed with runtime rules.
- If no verified recorded policy artifact exists for the sandbox, `policy --diff` refuses clearly (exit 2) rather than comparing desired against desired.
