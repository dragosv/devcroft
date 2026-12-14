## Why

Moving an embedded agent recipe to a new upstream version is manual. Someone
has to:

- notice the release;
- edit the version in four or five places in `agents/seed.toml`;
- download every artifact, hash it and compare the hash with the vendor's
  published digest;
- regenerate the recipe, and edit `src/agent_package/embedded.rs` by hand.

With seven recipes, and more coming from `add-agent-recipe-matrix`, this
copy-and-paste is where a wrong digest or a stale URL gets in. Re-measuring
the qualification row is the expensive part of an upgrade, and the busywork
around it shouldn't add to it.

**This is an interim tool, not the 1.0 direction.** The owner is looking for
something more dynamic for 1.0. This change automates today's
release-pinned process without changing its model, and it decides nothing
that would constrain the 1.0 design.

Homebrew was considered as the update channel and isn't one:

- The agents that need `macos_signature = "adhoc"` (Claude Code, Codex,
  Copilot CLI, Crush) are, in Homebrew, either casks that install the
  vendor's own hardened binary or only in a third-party tap. Casks and taps
  are both outside the `brew` layer.
- homebrew-core can't pin a version.

The cask metadata is still useful as a second source for a digest, and this
change uses it only that way.

## What Changes

- `scripts/gen-agent-recipes.py` gains two modes:
  - **`--check-updates`** asks each registry's upstream for its latest stable
    release and reports which recipes are behind. It changes nothing.
  - **`--bump <agent>`** (optionally with `--to <version>`) moves one recipe
    to a new upstream version. It:
    1. rewrites that recipe's version, component versions and artifact URLs,
       and its registry's `tag`, in `agents/seed.toml`;
    2. downloads each artifact and pins the SHA-256 it computed, after
       comparing it with the digest the vendor publishes;
    3. regenerates the recipe and removes the replaced version's file.
- Every digest is computed locally. A vendor digest that disagrees stops the
  bump. So does a Homebrew cask whose URL is the artifact's URL but whose
  SHA-256 differs. When the vendor publishes no digest, the bump says so, and
  the qualification row's `artifact-integrity` stays `unknown`, as
  `add-agent-recipe-matrix` requires.
- A bump never qualifies anything:
  - It removes the replaced version's qualification rows.
  - It adds no row for the new version, so `up` refuses the new version until
    someone measures it.
  - Any `macos_signature = "adhoc"` declaration carries over, and the
    re-signed receipt is measured with the rest of the row.
- The generator also writes the embedded recipe list in
  `src/agent_package/embedded.rs`. `--check` covers that list, so it can't
  drift from the seed.
- The `docs/agents.md` qualification table gets a bless mode in its existing
  test, so the table can be regenerated after rows are removed.
- Nothing runs at devcroft runtime. There's no new command, no recipe schema
  change and no new dependency: the script uses only Python's standard
  library.

## Capabilities

### New Capabilities

- (none)

### Modified Capabilities

- `agent-packages` (`add-agent-packages`): an embedded recipe's new version
  is produced from vendor sources with locally verified digests, and it ships
  unqualified until it's measured.

## Impact

- **Code:**
  - `scripts/gen-agent-recipes.py`.
  - `src/agent_package/embedded.rs`, which becomes generated.
  - `tests/agent_qualification_record.rs`, which gets the bless mode.
- **Data:** `agents/seed.toml` and `agents/recipes/` change through the tool.
  `agents/qualification-record.toml` loses a bumped version's rows.
- **Network:** only when the developer runs the tool: GitHub's releases API,
  the npm registry, Anthropic's release channel, the Homebrew cask API and
  the artifacts themselves. CI's `--check` stays offline.
- **Other changes:**
  - Amends `add-agent-packages`' recipe-ownership requirement by an explicit
    task.
  - Builds on `add-agent-recipe-matrix`'s published-digest rule and
    registries. Cursor and Qwen Code (with its private Node) are handled
    once that change adds them.
- **Boundary:** none.
