## Context

Embedded agent recipes are generated from `agents/seed.toml` by
`scripts/gen-agent-recipes.py`. The generator is offline and deterministic:
it renders each seed entry into `agents/recipes/<name>/<version>.toml`, and
`--check` fails CI on drift. Everything version-specific in the seed is typed
by hand:

- the registry `tag`;
- the recipe `version` and `components`;
- each platform's artifact URL and `sha256`.

`src/agent_package/embedded.rs` lists the recipe files in `include_str!`
calls, also by hand. `agents/qualification-record.toml` holds measured rows
keyed by `recipe_version` and `artifact_digest`. `up` refuses a recipe that
has no row for the current platform or whose row is unqualified.
`docs/agents.md` embeds a table rendered from the record by
`QualificationRecord::render_markdown_table`, and a test asserts the two
match.

The seed has three registry shapes:

- **GitHub repositories** (`owner/repo`): goose, opencode, codex, crush,
  copilot.
- **An npm package URL** (`registry.npmjs.org/<pkg>`): amp.
- **Anthropic's release bucket** (`downloads.claude.ai/claude-code-releases`):
  claude-code. Its `stable` object names the current version, and
  `<version>/manifest.json` holds each platform's checksum.

`add-agent-recipe-matrix` adds Cursor (no published digest) and Qwen Code (an
npm bundle plus a private Node from nodejs.org), and requires that
`artifact-integrity` pass only against a vendor-published digest.

This change is interim. The 1.0 update model is undecided, and the owner
wants something more dynamic.

## Goals / Non-Goals

**Goals:**
- One command reports which embedded recipes are behind upstream.
- One command moves a recipe to a new version, with every digest computed
  locally and checked against the vendor's, and the result ready for
  qualification.
- The embedded recipe list can't drift from the seed.
- Nothing about the runtime, the recipe schema or the qualification model
  changes. A 1.0 design can replace this script without migrating anything.

**Non-Goals:**
- Qualifying the new version, or automating any probe.
- Any runtime update path: devcroft never checks for or fetches a newer
  recipe.
- A scheduled CI job that opens update pull requests. That's a possible
  follow-up, and it would need its own review of tokens and network.
- Keeping two versions of one agent embedded at once.
- Homebrew as a source of versions or artifacts.

## Decisions

### D1. Extend the generator; don't add a tool
The bump lives in `scripts/gen-agent-recipes.py`, next to the renderer whose
output it has to match, and uses only the standard library (`urllib`,
`hashlib`, `json`, `tomllib`).

*Alternative:* a Rust `xtask`. Rejected for an interim tool: it would add a
crate to the workspace and to packaging review, for a script that runs on a
developer's machine.

### D2. Rewrite the seed textually, scoped and counted
`tomllib` reads TOML but doesn't write it, and the seed's comments are
documentation. The bump therefore edits text inside the one recipe block and
its registry block:

1. replace the old tag with the new tag, and the old version with the new
   version;
2. replace each artifact's URL;
3. replace each artifact's `sha256` with the digest just computed.

It knows how many replacements to expect: the registry tag, `version`, each
component equal to the old version, and each artifact. Any other count stops
the bump, before anything is written. After writing, it re-parses the seed
with `tomllib` and checks that the recipe has exactly the intended values.

The tag template is derived from the current pair by stripping the version
from the tag (`rust-v0.177.4` with `0.177.4` gives `rust-v{}`), so the seed
needs no new field. A component whose version isn't the recipe's version (for
example a private Node) isn't touched, and the bump lists it as left as-is.

*Alternative:* a TOML round-trip library. Rejected: it's not in the standard
library, and comment preservation is the property that matters here.

### D3. One resolver per registry shape, vendor digest required where published
| Shape | Latest version | Published digest |
|---|---|---|
| GitHub `owner/repo` | `GET /repos/<r>/releases/latest`, which excludes drafts and prereleases | the release asset's `digest` (`sha256:…`). If the release has a checksum file, it's cross-checked too |
| npm `registry.npmjs.org/<pkg>` | `dist-tags.latest` | `dist.integrity` (SHA-512), checked on the same downloaded bytes before the SHA-256 is pinned |
| Anthropic bucket | the `stable` object | `<version>/manifest.json`'s `platforms.<platform>.checksum` |

`--to <version>` skips the "latest" lookup but not the digest check. When a
shape publishes no digest (Cursor, once `add-agent-recipe-matrix` adds it),
the bump pins the digest of the first download and prints that the row's
`artifact-integrity` will be `unknown`.

A `GITHUB_TOKEN` in the environment is used only to raise the API rate limit.
It's never printed or written.

### D4. Homebrew as a second source, matched by URL only
The bump downloads the cask list from `formulae.brew.sh/api/cask.json` once
per run. For each artifact, it looks for casks whose `url`, or whose
per-architecture variation `url`, is exactly the artifact's URL.

- A match whose `sha256` differs stops the bump.
- A match that agrees is reported as a second confirmation.
- No match is reported, and nothing changes.

The bump never looks a cask up by name. Homebrew names collide with other
projects: `amp` is a text editor, `goose` a migration tool and `copilot` AWS
Copilot. Cask data is never the pinned digest, and its absence never blocks
a bump.

*Alternative:* no second source. Kept as an option, because the check is
cheap: on 2026-12-13 the Claude Code and Copilot CLI casks matched the pinned
URL and SHA-256 exactly.

### D5. Treat every response as untrusted
- A version string has to match `[0-9A-Za-z][0-9A-Za-z.+_-]*` and contain no
  `/` or `..`.
- A new URL has to be `https` on the same host as the old one, with the same
  path shape apart from the version.
- Downloads are capped in size and are hashed only. The script never
  extracts or executes them; header and ABI checks belong to materialization
  and qualification.
- A redirect off `https` is refused.

### D6. Replacing a version drops its rows; new versions start row-less
The embedded catalog holds one version per agent, so a bump:

- deletes the old recipe file;
- removes the old version's `[[rows]]` from `agents/qualification-record.toml`
  (git keeps the history);
- adds no row for the new version.

`up` then fails with "no qualification record row exists" until someone
measures the new version. A row for an unshipped version would otherwise
leave `docs/agents.md` describing an agent that no longer ships.

The `docs/agents.md` table is regenerated by a bless mode in
`tests/agent_qualification_record.rs`
(`DEVCROFT_BLESS=1 cargo test --test agent_qualification_record`), so the
renderer stays in Rust and isn't duplicated in Python. Writing the file
happens only in the test, and only under that variable.

### D7. The generator owns the embedded list
`src/agent_package/embedded.rs` gets a marked, generated region with one
`include_str!` per seed recipe, and `--check` verifies it. Code outside the
region stays hand-written.

### D8. Interim by construction
Everything is in `scripts/`, data files and a test. No product code path,
recipe field or user-visible surface changes. A 1.0 model could, for example,
resolve versions dynamically with qualification decoupled from the release;
it can delete this script without a migration. Nothing here assumes that
recipes stay embedded, that versions move once per release, or that only the
maintainer qualifies.

## Risks / Trade-offs

- [A vendor renames an asset between releases] → The bump stops, naming the
  URL that returned 404, and the seed is left unchanged. The developer edits
  the seed by hand.
- [`releases/latest` is mislabeled, or a vendor marks a broken release as
  latest] → Qualification catches it. `--to` pins a specific version.
- [A Homebrew cask lags or uses a different asset] → No URL match, so no
  check, never a failure. A cask is a confirmation, not a requirement.
- [Textual rewriting misses an unusual seed layout] → Counted replacements
  plus a re-parse refuse instead of writing a partial seed.
- [Removing rows loses the measured history from the working tree] → It stays
  in git. The record describes what ships, not what shipped.

## Migration Plan

None for users. For maintainers, the first run of the new generator rewrites
`embedded.rs` into the generated region, which is a no-op in content.
Rollback is reverting the script.

## Open Questions

- Should `--check-updates` exit non-zero when a recipe is behind, so a future
  scheduled job can use it? Initially it exits 0 and prints a report.
- Should Qwen Code's private Node be bumpable on its own (`--component node`),
  or stay manual? Deferred until `add-agent-recipe-matrix` adds that recipe.

## Measurement (2026-12-13, macOS arm64, task 5.1)

`--check-updates` against the real upstreams, exit 0:

```text
goose: pinned 1.62.0, latest 1.63.0 (behind)
opencode: pinned 2.5.1, latest 2.5.1 (up to date)
claude-code: pinned 2.1.332, latest 2.1.332 (up to date)
codex: pinned 0.177.4, latest 0.177.4 (up to date)
crush: pinned 1.0.0, latest 1.0.0 (up to date)
copilot: pinned 1.0.125, latest 1.0.125 (up to date)
amp: pinned 0.0.1797177637-gd129ff, latest 0.0.1797177637-gd129ff (up to date)
```

All three resolver shapes answered: GitHub for five recipes, the Anthropic
bucket and npm for one each.

`--bump goose` ran for real:
- It changed exactly 7 seed lines: the tag, `version`, the component, and
  two URLs and two digests.
- Both artifacts were verified against GitHub's asset digests:
  - `goose-aarch64-apple-darwin.tar.gz`: `sha256:853313024acb9430620321b9df012bb4de7fd11d62614e1b95012a86fe5563ca`,
    58,084,443 bytes;
  - `goose-aarch64-unknown-linux-musl.tar.gz`: `sha256:57a07d3ab07b18437fa2f85ad3a92157976564b6492f1e22bafcd494fa33bd77`,
    50,744,660 bytes.
- No Homebrew cask carries either URL.
- It removed one row (goose 1.62.0).

After the bump:
- `--check` passed, and so did `cargo fmt --check`.
- `DEVCROFT_BLESS=1` removed goose's line from the `docs/agents.md` table.
- `agent list` showed `goose 1.63.0 … status=unmeasured on macos-arm64`.
- `up --agent goose` failed at layer `config`: "embedded recipe `goose`
  1.63.0 is not qualified on macos-arm64 … no qualification record row
  exists".

The goose 1.62.0 row that the bump removed was already unqualified
(`osc7501-transport` skipped), so the bump took away no qualification.

The working tree was restored to 1.62.0 afterwards. Keeping 1.63.0 is the
owner's call, and it needs a qualification run.

The bump exposed one coupling. `tests/agent_qualification_record.rs` expected
goose's refusal to name `osc7501-transport`, a reason that came from the
1.62.0 row. The test now derives the expected reason from the embedded
record and the embedded recipe's version. It passes before and after the
bump.

CI's packaging job listed `agents/recipes/goose/1.62.0.toml` and
`opencode/2.5.1.toml` by name, so the first bump would also have failed it.
The job now checks every `agents/recipes/*/*.toml`.
