## ADDED Requirements

### Requirement: A macOS agent artifact can be re-signed ad-hoc
A recipe artifact for a macOS platform MAY declare `macos_signature = "adhoc"`.
After the artifact's published SHA-256 verifies and before the object is
published, devcroft SHALL replace the code signature of every Mach-O file the
artifact yields with an ad-hoc signature without the hardened runtime, using
its own signer and no host tool. The new signature SHALL carry no
entitlements, no certificate and no team identifier. The result SHALL be a
pure function of the verified bytes. An artifact declared this way that
yields no Mach-O, a file the signer can't re-sign in place, and the field on a
Linux artifact or with another value SHALL fail at layer `config` for the
declaration and layer `provider` for materialization, publishing nothing. An
artifact without the field SHALL be published as downloaded, and its recipe
SHALL keep its `object_id` and `recipe_digest`.

#### Scenario: The redirect reaches a hardened vendor binary
- **WHEN** the `claude-code` recipe, declaring `macos_signature = "adhoc"`, is
  started by `agent run` on `macos-arm64`
- **THEN** devcroft's redirect library is loaded in the agent process, and a
  literal `/bin/sh -c true` the agent starts runs the sandbox's shell instead
  of failing with `EPERM`

#### Scenario: Verification comes first
- **WHEN** the downloaded artifact's SHA-256 doesn't match the recipe
- **THEN** materialization fails before any file is re-signed, and nothing is
  published

#### Scenario: Reproducible bytes
- **WHEN** the same artifact is materialized twice into empty stores
- **THEN** both objects have the same content digest

#### Scenario: Declared where it can't apply
- **WHEN** a recipe declares `macos_signature = "adhoc"` on a
  `linux-aarch64` artifact, or `macos_signature = "developer-id"`
- **THEN** the recipe is refused at layer `config`

### Requirement: A re-signed object is disclosed and qualified by both digests
`agent list` SHALL mark a recipe that re-signs on a platform as re-signed
there. `up` SHALL print exactly one line when it publishes or starts a
re-signed object, naming the recipe, that the vendor's signature and the
hardened runtime were removed, and why. The qualification record SHALL keep
the published `artifact_digest` and SHALL carry the re-signed content's
`object_digest` for every artifact declared `macos_signature = "adhoc"`; a
row without it SHALL NOT qualify that recipe. This amends `add-agent-packages`'
qualification-record requirement.

#### Scenario: agent list
- **WHEN** the user runs `agent list` on `macos-arm64`
- **THEN** `claude-code` is marked re-signed (ad-hoc) on that platform

#### Scenario: A row without the re-signed digest
- **WHEN** the qualification record has a passing row for a re-signing recipe
  with no `object_digest`
- **THEN** the recipe is reported unqualified, naming the missing digest
