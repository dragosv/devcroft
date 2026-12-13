## ADDED Requirements

### Requirement: A macOS agent artifact can be re-signed ad-hoc
A recipe artifact for a macOS platform MAY declare `macos_signature = "adhoc"`.
After the artifact's published SHA-256 verifies and before the object is
published, devcroft SHALL replace the code signature of every signable Mach-O
image the artifact yields (`MH_EXECUTE`, `MH_DYLIB`, `MH_DYLINKER`,
`MH_BUNDLE`) with an ad-hoc signature without the hardened runtime, using its
own signer and no host tool. An image already signed ad-hoc without the
hardened runtime and without a certificate (what a linker writes) SHALL be
kept as it is. The new signature SHALL carry no entitlements, no certificate
and no team identifier. The result SHALL be a pure function of the verified
bytes, and the object's receipt SHALL NOT depend on the `umask` of the
process that built it: the published object's modes are canonical
(directories and executables `0555`, other files `0444`). Universal (fat)
Mach-O stays refused by the header check, as for any agent artifact.

The following SHALL fail, publishing nothing: the field on a Linux artifact
or with another value (layer `config`); and, at materialization (layer
`provider`), a declared artifact that yields no signable image, and an image
the signer can't re-sign in place: unsigned, a signature that doesn't end
the file, an executable without `__TEXT`, or a new signature that wouldn't
fit; and a hard link from one artifact into a file of another artifact with
a different `macos_signature`, refused before anything is modified. An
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

#### Scenario: A linker-signed library in the same artifact
- **WHEN** a declared archive holds a hardened executable and a dylib signed
  ad-hoc by its linker
- **THEN** the executable is re-signed, the dylib is kept byte for byte, and
  the object is published

#### Scenario: The umask doesn't change the receipt
- **WHEN** the same declared artifact is materialized under `umask 022` and
  under `umask 077`
- **THEN** both objects have the same receipt

#### Scenario: A hard link into an artifact that doesn't re-sign
- **WHEN** a recipe's re-signing artifact holds a hard link to a file that an
  earlier artifact of the recipe, without `macos_signature`, extracted
- **THEN** materialization fails at layer `provider` naming the link, the
  earlier artifact's bytes are unchanged, and nothing is published

#### Scenario: Declared where it can't apply
- **WHEN** a recipe declares `macos_signature = "adhoc"` on a
  `linux-aarch64` artifact, or `macos_signature = "developer-id"`
- **THEN** the recipe is refused at layer `config`

### Requirement: A re-signed object is disclosed and qualified by its digest
`agent list` SHALL mark a recipe that re-signs on a platform as re-signed
there, on any host. Exactly one line SHALL name the recipe, say that the
vendor's signature and the hardened runtime were removed, and why: from `up`
once the sandbox is up, including when it already was, and never from an
`up` that fails; from
`agent install` when it publishes the object; and from `agent run` when it
materializes the object again. The qualification record SHALL keep the
published `artifact_digest`. When any artifact of the recipe on a row's
platform declares `macos_signature = "adhoc"`, the row SHALL carry
`object_digest`, the store receipt of the whole re-signed object; a row
without it SHALL NOT qualify that recipe. For an embedded recipe, an object
whose receipt isn't the `object_digest` of a qualified row SHALL be refused
at layer `config` by the same check in `up`, before teardown, and in
`agent run`, before the agent starts, whether the object was found in the
store or built again. This amends `add-agent-packages`'
qualification-record requirement.

#### Scenario: agent list
- **WHEN** the user runs `agent list` on `macos-arm64`
- **THEN** `claude-code` is marked re-signed (ad-hoc) on that platform

#### Scenario: A row without the re-signed digest
- **WHEN** the qualification record has a passing row for a re-signing recipe
  with no `object_digest`
- **THEN** the recipe is reported unqualified, naming the missing digest

#### Scenario: A different object than the one measured
- **WHEN** a re-signing embedded recipe has a qualified row, and the object
  `up` materializes has a different receipt (the signer changed)
- **THEN** `up` fails at layer `config`, naming both digests, and the running
  sandbox is unchanged

#### Scenario: The object is rebuilt while the keeper is up
- **WHEN** the sandbox is up with a re-signing embedded recipe, its object is
  removed from the store, and `agent run` builds it again with a signer that
  writes different bytes
- **THEN** `agent run` fails at layer `config`, naming both digests, and the
  agent doesn't start

#### Scenario: The disclosure line
- **WHEN** `up` starts a sandbox with a re-signing recipe, then runs again on
  the healthy sandbox, then fails on another sandbox before its keeper starts
- **THEN** the first two print the line once each and the failed one prints
  none
