## Why

Eleven agents run in a sandbox from a provider closure (`docs/agents.md`), but
only three ship as embedded recipes for `agent run` (Claude Code, Goose,
OpenCode), and the qualification record has rows for two of them and the `fx`
comparator. The other eight exist for a user only as a closure sample, with
no pinned object, no broker wiring and no row that says what was measured.
The owner wants every agent that can be packaged to have a recipe and a row.

## What Changes

- Embedded recipes, pinned on `macos-arm64`, for six more agents:
  - **Codex**, **Crush** and **Copilot CLI** from their vendors' GitHub
    release tarballs;
  - **Amp** from its `darwin-arm64` npm package, which carries a native
    binary;
  - **Cursor** from `downloads.cursor.com`'s `agent-cli-package`;
  - **Qwen Code** from its npm bundle with a private Node from nodejs.org.
- A seventh recipe, **pi**, from its GitHub release (added 2026-12-31). It
  reads its endpoint only from its own JSON file, so a recipe's broker gains
  `endpoint_json`, which `up` writes at each start (design D11).
- Each recipe's `[auth.<mode>]` comes from the broker measurements already in
  `docs/agents.md` ("Whose endpoint can be moved"), re-measured on the pinned
  version. Cursor, which can't be brokered, ships a mode without a broker.
- Each pinned macOS binary is checked for the hardened runtime without the
  DYLD entitlement, and its artifact declares `macos_signature = "adhoc"`
  where it has to (`add-agent-adhoc-resign`).
- One qualification row per recipe (`macos-arm64`, `agent run`, its default
  auth mode), with the probes this host can run measured for real:
  `artifact-integrity`, `header-abi`, `readonly-object`, `path-unchanged`,
  `sandbox-exec`, `broker-route` with a dummy key. `workspace-edit-test` and
  `osc7501-transport` are recorded `skipped`, so every new row stays
  unqualified and `up` keeps refusing the embedded recipes. `agent run` from
  a user copy isn't gated.
- `artifact-integrity` passes only against a digest the vendor publishes
  (a GitHub release digest or checksum file, npm's `integrity`, nodejs.org's
  `SHASUMS256.txt`). Cursor publishes a `.sha256` file alongside its pinned archive.
- **Aider** and **Antigravity** get no recipe. `docs/decisions.md` records
  why: Aider is a Python application with no self-contained artifact, and
  Antigravity needs `network.loopback = "any"`, which is Linux-only, and no
  Linux host is measured here.

## Capabilities

### New Capabilities

- (none)

### Modified Capabilities

- `agent-packages` (`add-agent-packages`): the embedded catalog grows by six
  recipes with measured rows, and a row's `artifact-integrity` passes only
  against a vendor-published digest.

## Impact

- **Data:** `agents/seed.toml`, six new files under `agents/recipes/`,
  `src/agent_package/embedded.rs`, `agents/qualification-record.toml`.
- **Code:** none expected. If a pinned agent's endpoint can only be moved by
  a command-line flag (Codex measured so on 0.161.0), the recipe schema needs
  a way to pass the broker endpoint as an argument; that would be a small
  `agent-packages` addition decided in design D3, after the measurement.
- **Docs:** `docs/agents.md` (packaged-agent status and the generated
  qualification table), `docs/decisions.md` (Aider, Antigravity).
- **Hosts:** none. Linux rows aren't measured in this change.
- **Downloads:** the six artifacts and one Node tarball, during measurement and
  for any user who runs these recipes.
