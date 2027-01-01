## Context

Phases 1 and 2 established `StatusView` (`schema_version = 1`), bounded `logs --service` with verified attribution, and the valid OpenSSH tunnel hint (`ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft`). Phase 3 completes the operational diagnostics story for endpoints, readiness waiting, and streaming logs.

## Decisions

### D1: Persisted topology and three-way separation for endpoints
`up_process` persists three backwards-compatible fields in `Meta`:
- `network_isolated: Option<bool>`: `Some(true)` (`"private_namespace"`), `Some(false)` (`"shared_loopback"`), or `None` on legacy `Meta` (`"unknown"` — never guessed).
- `declared_ports: Vec<u16>`: the sandbox's effective `[network] ports`.
- `service_port_bindings: Vec<ServicePortBinding>`: `(service, var, port, source)` capturing allocated ports, explicit `network.services.<name>.port` entries, and private-namespace `var`-only resolved ports.

`StatusView.recorded` exposes:
- `topology`: `"private_namespace"`, `"shared_loopback"`, or `"unknown"`.
- `endpoints`: sorted list of `EndpointDto`, each keeping four facts explicitly separate:
  1. **Grant:** `port`, `source` (`"declared_port"` | `"allocated"` | `"service_port"`), optional `service`, optional `var`.
  2. **Reachability topology:** `"namespace_local_via_ssh_tunnel"` (with `tunnel_hint = Some("ssh -L <local>:127.0.0.1:<port> -N <name>.devcroft")`), `"host_loopback"` (when running and shared loopback, `tunnel_hint = None`), `"not_running"` (when keeper is down), or `"unknown"` (when topology is unrecorded). Never deduces a URL scheme (`http://`, `postgres://`, etc.) from the port number.
  3. **Observed listener:** `"not_probed"` (a port grant does not prove a process is currently listening on it).
  4. **Service readiness:** reconciled from `observed.services` when linked to a service (`"ready"`, `"not_ready"`, `"no_probe"`, or `"unknown"`).

### D2: `status --wait [--timeout <secs>] [--json]`
`lifecycle::wait_for_services` polls service state until a terminal outcome or deadline (default 30s, configurable with `--timeout <secs>`):
- `no_services` (exit 0): sandbox declares no services and supervisor reports none.
- `ready` (exit 0): every declared/observed service is running (or cleanly exited) AND every service with a readiness probe reports `ready` (with at least one probed service).
- `started_no_probe` (exit 0): every declared/observed service is running (or cleanly exited) and NO service declares a readiness probe — explicitly distinct from `ready` so callers never mistake "started without a probe" for verified readiness.
- `failed` (exit 1): any service entered `failed` or `skipped` state.
- `supervisor_unreachable` (exit 5): services were declared, the keeper is not running or the supervisor socket cannot be reached once the wait settles/times out (or immediately when keeper is `not_running`/`stale`).
- `timeout` (exit 1): deadline elapsed while services remained `pending`/`not_started`/`not_ready`.

`status --wait --json` emits a single JSON document containing the final `StatusView` plus `wait: { outcome, elapsed_ms, timeout_secs, detail }`.

### D3: Streaming `logs --follow` (`-f`) with explicit semantics
`lifecycle::follow_logs` emits the initial bounded snapshot (respecting `--tail` and `--service`), then tails the active file(s) using polling with explicit inode + size tracking:
- **Truncate:** when `file_len < offset` on the same `(dev, ino)`, emits a single diagnostic note to stderr (`log truncated; continuing from start`), resets `offset = 0`, and discards any incomplete trailing line buffer.
- **Recreate / rotate:** when `(dev, ino)` changes on the path, emits a single diagnostic note to stderr (`log recreated; following new file`), reopens the new inode at `offset = 0`, and discards any incomplete trailing line buffer.
- **Partial lines:** bytes without a terminating `\n` are retained in a per-source buffer (capped at `MAX_PARTIAL_LINE_BYTES = 1 MiB`) until `\n` arrives, so `--service` attribution is always evaluated on complete lines and partial writes never split output.
- **Invalid UTF-8 bytes:** operates on raw `Vec<u8>`; piped streams preserve exact bytes, while TTY streams pass complete lines through `escape_terminal_controls`.
- **Missing source:** refuses upfront if the required log source does not exist (never falling back to keeper logs when `--service` is set); if a followed file is unlinked while following, emits one stderr note (`log source removed; stopping follow`) and exits cleanly (exit 0).
