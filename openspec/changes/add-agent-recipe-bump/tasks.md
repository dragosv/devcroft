## 1. Generator owns the embedded list

- [x] 1.1 Add a marked generated region to `src/agent_package/embedded.rs` (design D7) and have `scripts/gen-agent-recipes.py` write one `include_str!` entry per seed recipe into it. `--check` fails on drift and names the missing or extra recipe. Confirm the region's content is unchanged on the first run.
- [x] 1.2 Run `--check` where CI sees it. Today nothing runs it, although the script's docstring says CI does. Either add a step to `.github/workflows/ci.yml` or add a test that runs it. Check that a hand-edited recipe fails it.

## 2. Upstream resolvers and verification

- [x] 2.1 Implement the three registry resolvers of design D3 (GitHub `releases/latest` plus the asset `digest`, npm `dist-tags.latest` plus `dist.integrity`, Anthropic's `stable` plus `manifest.json`), with an optional `GITHUB_TOKEN` that's never printed.
- [x] 2.2 Implement the untrusted-input checks of design D5: version string shape, same host and path shape, `https` only including redirects, a size cap, hash-only downloads.
- [x] 2.3 Implement the Homebrew cross-check of design D4: one `cask.json` download per run, URL-equality matching including `variations`, stop on disagreement, never by name, never authoritative.

## 3. `--check-updates` and `--bump`

- [x] 3.1 `--check-updates`: report each recipe's pinned and latest version. Write nothing, exit 0.
- [x] 3.2 `--bump <agent> [--to <version>]`: the scoped, counted textual seed rewrite of design D2. Write the seed and recipes only after every artifact is downloaded and verified, then re-parse the seed and check the intended values. Remove the replaced recipe file, regenerate, and print the components left as they were and whether each artifact had a published digest and a cask confirmation.
- [x] 3.3 Remove the replaced version's `[[rows]]` from `agents/qualification-record.toml` (design D6). Add no row for the new version, and keep `macos_signature` as declared.
- [x] 3.4 Add a bless mode to `tests/agent_qualification_record.rs` (`DEVCROFT_BLESS=1`) that rewrites the `docs/agents.md` table between its markers. Have `--bump` print the command.
- [x] 3.5 Test the script offline against recorded fixtures in a scratch copy of the seed: a clean bump; vendor digest mismatch; cask mismatch; cask by name ignored (`amp`); a URL on another host; an unexpected replacement count; a missing published digest. Each refusal leaves every file byte-identical.

## 4. Amend `add-agent-packages`

- [x] 4.1 Add a note in `add-agent-packages`' design or tasks, wherever its seed and generator are described, that embedded recipe versions now move through `--bump` (this change). Its recipe-ownership requirement is unchanged in substance: the recipes are still reproducible from committed inputs.

## 5. Use it once, document, verify

- [x] 5.1 Run `--check-updates` against the real upstreams and record the output in this change. If goose is behind (1.63.0 existed on 2026-12-13), bump it for real, then check that `up` refuses the new version with "no qualification record row exists" and that `agent list` shows it unqualified. Don't qualify it in this change.
- [x] 5.2 `CONTRIBUTING.md`: the upgrade procedure (`--check-updates`, `--bump`, qualification, bless, commit), labeled as interim until the 1.0 update model is decided.
- [x] 5.3 Run `python3 scripts/gen-agent-recipes.py --check`, `cargo fmt --all -- --check`, `cargo clippy --locked -- -D warnings`, `cargo test --locked --test agent_qualification_record` and `cargo test --locked --test cli_help_and_version` on macOS. Report what was skipped.
- [x] 5.4 `openspec validate add-agent-recipe-bump --type change --strict`.
