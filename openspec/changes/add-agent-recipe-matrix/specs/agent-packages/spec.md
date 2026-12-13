## ADDED Requirements

### Requirement: Every packageable measured agent ships a recipe and a row
The embedded catalog SHALL include a recipe for Codex, Crush, Copilot CLI,
Amp, Cursor agent and Qwen Code on `macos-arm64`, each pinned to a vendor
release, and the qualification record SHALL carry one row per recipe for
`agent run` with its default auth mode. Every mandatory probe on such a row
SHALL record what was measured on the named host, `skipped` for a probe that
host can't run, or `unknown` where no measurement can decide it. A row with
a probe that isn't `pass` SHALL leave its recipe unqualified, so `up` refuses
the embedded recipe while `agent run` from a user copy still starts it.

#### Scenario: A new recipe is listed and refused until qualified
- **WHEN** the user runs `agent list` on `macos-arm64`
- **THEN** `codex`, `crush`, `copilot`, `amp`, `cursor-agent` and `qwen-code`
  are listed with `unqualified on macos-arm64`, each naming its non-passing
  probes, and `up` with one of them selected fails at layer `config`

#### Scenario: A user copy runs
- **WHEN** a copy of one of these recipes is in the user's recipe directory
  and the user runs `agent run <recipe>` with a dummy key
- **THEN** the agent starts from its read-only object and its first model
  request reaches the broker, or, for Cursor, its vendor's host

### Requirement: Artifact integrity passes only against a published digest
A row's `artifact-integrity` probe SHALL be `pass` only when the recipe's
SHA-256 matches a digest the vendor publishes for that artifact: a release
asset digest or checksum file, the npm registry's `integrity` checked on the
same tarball, or nodejs.org's `SHASUMS256.txt`. When the vendor publishes no
digest, the probe SHALL be `unknown`, with a note saying the SHA-256 was
pinned at first download.

#### Scenario: No published digest
- **WHEN** the Cursor agent's `agent-cli-package.tar.gz` is pinned
- **THEN** its row's `artifact-integrity` is `unknown`, naming the missing
  published digest, and the row is unqualified
