## ADDED Requirements

### Requirement: An embedded recipe's new version comes from vendor sources with locally verified digests
The repository SHALL provide a maintainer tool that reports which embedded
recipes are behind their upstream's latest stable release without changing
any file, and that moves one recipe to a named or latest upstream version.

**Moving a recipe.** The tool SHALL:
- rewrite only that recipe's version, the component versions equal to it,
  its artifact URLs and digests, and its registry's tag in the committed
  seed;
- compute every pinned SHA-256 from bytes it downloaded itself;
- regenerate the recipe and the embedded recipe list from the seed.

**When the tool refuses.** The tool SHALL refuse, and leave every file
unchanged, when:
- a computed digest disagrees with a digest the vendor publishes for that
  artifact;
- a Homebrew cask whose download URL equals the artifact's URL carries a
  different SHA-256;
- a version string or URL from upstream leaves the expected shape: a version
  containing `/` or `..`, a URL on another host, or a redirect off HTTPS;
- the seed rewrite doesn't make exactly the expected replacements.

**Other rules.**
- The tool SHALL NOT look up a Homebrew cask by name, and SHALL NOT use cask
  data as the pinned digest.
- When the vendor publishes no digest, the tool SHALL say so, and the new
  version's `artifact-integrity` probe SHALL be `unknown`.
- The tool SHALL NOT run at devcroft runtime, and SHALL NOT change the
  recipe schema.
- The generator's check mode SHALL fail when the embedded recipe list
  differs from the seed.

#### Scenario: Report without change
- **WHEN** the maintainer asks which recipes are behind and goose's upstream latest is newer than the seed's
- **THEN** goose is reported with both versions, and no file changes

#### Scenario: Vendor digest disagrees
- **WHEN** a downloaded release asset's SHA-256 differs from the asset digest GitHub publishes for it
- **THEN** the bump stops naming the artifact and both digests, and the seed, the recipes and the embedded list are unchanged

#### Scenario: Homebrew cask disagrees
- **WHEN** the Claude Code cask's URL equals the new artifact's URL and its SHA-256 differs from the one computed
- **THEN** the bump stops naming both digests and the cask

#### Scenario: Same name, other project
- **WHEN** the amp recipe is bumped and Homebrew has a formula named `amp` that is a different program
- **THEN** no Homebrew data is consulted for amp, and the bump reports that it found no second source

#### Scenario: Unexpected asset location
- **WHEN** the new release's asset URL is on a host other than the pinned artifact's host
- **THEN** the bump stops, naming the URL, and writes nothing

#### Scenario: Embedded list drift
- **WHEN** `agents/seed.toml` gains a recipe and `src/agent_package/embedded.rs` doesn't list it
- **THEN** the generator's check mode fails, naming the missing recipe

### Requirement: A bumped recipe version ships unqualified until it is measured
Moving a recipe to a new version SHALL remove the replaced version's recipe
file and its qualification rows, and SHALL NOT add a row for the new version.
An embedded recipe version without a qualifying row for the current platform
SHALL be refused by `up` as before. A recipe's `macos_signature` declarations
SHALL carry over to the new version unchanged, and the re-signed object's
receipt SHALL be recorded only by a qualification run.

#### Scenario: Bumped and not yet measured
- **WHEN** goose is bumped from 1.62.0 to 1.63.0 and no qualification run has recorded a row for 1.63.0
- **THEN** `up` with the embedded goose recipe fails, saying that no qualification record row exists, and `agent list` shows 1.63.0 as unqualified

#### Scenario: Re-signed agent bumped
- **WHEN** claude-code, which declares `macos_signature = "adhoc"`, is bumped
- **THEN** the new recipe still declares it, and no re-signed receipt is recorded until the new version is qualified
