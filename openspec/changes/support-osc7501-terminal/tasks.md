## 1. Establish the protocol baseline

- [x] 1.1 Pin the herdr-core revision (`herdrdev/herdr-core@23bae62a2c6e7d8f8580b56f5f8cbe0b882e5c46`, `vendor/ghostty@1e5cdb865807abc990181efb8ebfa9122955cce2`). Extract its actual query, reply, report and framing into deterministic fixtures (`tests/osc7501_transport.rs`). Record the shell and SSH results on the unmodified implementation.
- [x] 1.2 Give each fixture its own terminal. Put the agent-side PTY in raw mode and bound the reply wait. Cover `T01`–`T10`: both directions, immediate output, no newline, arbitrary splits, coalescing, unknown fields, silent terminals, non-reporting processes, concurrent sessions and reconnects (`tests/osc7501_transport.rs`).

## 2. Qualify the existing interactive paths

- [x] 2.1 Handle terminal setup failures, interruptions and restoration in the exec client (`src/exec.rs`: `ExecError::Terminal`, `EINTR`-retrying `tcgetattr`/`tcsetattr`, blocking forwarded signals and enabling raw mode strictly after `SpawnOk`). Check Ctrl-C while waiting for spawn and restoration on spawn refusal, termination and hangup (`tests/osc7501_transport.rs`).
- [x] 2.2 Verify the shell and SSH PTY paths against the same byte comparisons (`T12`, including `ssh_t12_pty_negotiation_fragmentation_and_concurrent_t08`). Make `devcroft logs` escape C0 and C1 controls on a TTY and leave piped output unchanged (`src/lifecycle/status.rs::logs_bytes` + `escape_terminal_controls`, `src/bin/devcroft.rs::cli_logs`), and check that viewing recorded logs cannot produce a live status event.
- [ ] 2.3 After `add-agent-packages` task 0.3, record a live negotiation and real state transition in `hc ls` with `fx` pinned in a mise `http:` qualification project (or another native emitter) and driven by `fake-llm`, naming the emitting agent and its version, terminal, protocol revision and platform. Publish the measured coverage. *(Blocked on `add-agent-packages` task `0.3` supplying `fake-llm`.)*
