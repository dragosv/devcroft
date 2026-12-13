## Context

On macOS a sandbox has no view of its own, so devcroft loads a small library
into every process it starts, through `DYLD_INSERT_LIBRARIES`. The library
redirects an exec of `/bin/sh`, `/usr/bin/env` and other base names to the
sandbox's own files, and moves literal temp paths into the sandbox's temp
directory. It is compatibility, not a boundary (`docs/threat-model.md`): where
it's lost, Seatbelt refuses the exec with `EPERM` (`docs/known-gaps.md`, "On
macOS, absolute paths are redirected, and some programs lose the redirect").

dyld doesn't apply `DYLD_*` variables to a binary signed with the hardened
runtime unless it carries `com.apple.security.cs.allow-dyld-environment-variables`.
Agents arrive in recipes exactly as their vendors publish them. Claude Code
2.1.332 from `downloads.claude.ai` is hardened, signed by team `Q6L2SF6YDW`,
with `allow-jit`, `allow-unsigned-executable-memory`,
`disable-library-validation`, `automation.apple-events` and
`device.audio-input`, and without the DYLD entitlement. The nixpkgs build of
2.1.293 was ad-hoc signed without the hardened runtime, and got the library.
Node's official build is hardened and carries the entitlement.

`spikes/zerobrew-signer` (2026-12-11) parses thin and fat Mach-O, finds the
embedded signature's CodeDirectories, and recomputes their code-slot hashes in
place for ad-hoc or linker-signed files. It refuses certificate-signed files.

Agent materialization (`src/agent_package/store.rs`) downloads each artifact
and verifies its published SHA-256, extracts it into staging, checks tree
hygiene and every Mach-O's headers (`verify_object_headers`), publishes the
object read-only and records a content digest in its receipt. `object_id`
hashes the recipe's artifact declarations. The qualification record keys rows
on `artifact_digest`, the published SHA-256.

## Goals / Non-Goals

**Goals:**

- The redirect library loads into an agent whatever its vendor's signing,
  where the recipe asks for it.
- Integrity stays anchored on the vendor's published digest, checked before
  anything is modified, and the re-signed bytes are reproducible.
- No host tool: devcroft's own signer, no `codesign`.
- Nothing is silent: the recipe declares it, `agent list` and `up` say it, and
  the qualification record holds both digests.

**Non-Goals:**

- Re-signing provider closures or artifacts outside agent recipes. Nix's are
  already ad-hoc, and pixi's and mise's have their own materialization.
- Keeping the vendor's entitlements. Without the hardened runtime, JIT and
  unsigned executable memory need none, and an ad-hoc signature can't carry
  restricted ones.
- A certificate signature of devcroft's own. Ad-hoc is all dyld and AMFI need
  on Apple silicon for a binary run from a user's directory.
- Linux. ELF has no equivalent; `LD_PRELOAD` isn't how devcroft works there.

## Decisions

**D1. Measure before building.** Gate the change on a measurement, recorded in
`docs/known-gaps.md`: with Claude Code 2.1.332 and `DYLD_INSERT_LIBRARIES`
set, (a) does the library load in the hardened process, (b) does `DYLD_*`
remain in its own environment, and (c) in a child's? Then the same three after
an ad-hoc re-sign without the hardened runtime. If (a) already holds, stop and
record why. If (a) fails but (c) holds, the change still proceeds, since the
agent's own literal execs (`/bin/sh` for a `shell: true` spawn) and temp paths
need the library in the agent process itself; the measurement then also tells
how much is lost today.

**D2. Declared per artifact, macOS only.** A recipe artifact for a macOS
platform MAY set `macos_signature = "adhoc"`. Absent, the artifact is
published as downloaded. Declared on a Linux artifact, or with another value,
the recipe is refused at layer `config`. Every Mach-O file the artifact
yields is re-signed: the single binary, or each Mach-O member of an archive.
A declared artifact that yields no Mach-O fails materialization.
Alternatives: re-sign every agent's Mach-O by default (silent change to
vendor bytes, rejected); a global user setting (it isn't the user's per-agent
knowledge, and the record couldn't qualify it).

**D3. After verification, before the header check.** The step runs on staged
files, after `download_verified` checked the published SHA-256 and after
extraction, and before `verify_object_headers`, so the header and ABI check
sees the bytes that will run. A failure removes staging and publishes nothing,
like any materialization failure.

**D4. What the signer writes.** For each slice: a new embedded signature
SuperBlob holding one CodeDirectory (SHA-256, flags `CS_ADHOC` only, so no
`CS_RUNTIME`, and no team), the old CodeDirectory's identifier and page size,
an executable segment taken from `__TEXT` (flagged as the main binary for an
executable, without the entitlement-derived flags), the old Info.plist slot
hash when there was one, an empty requirements blob, and no entitlements, no
CMS blob and no alternate CodeDirectories. Code slots cover the file up to
the signature's offset; special slots hash the blobs written. It goes in the
`LC_CODE_SIGNATURE` region the old signature occupied, padded with zeros;
`datasize` keeps the region's size, as `codesign` does when it reserves room,
so the load commands don't change. A file whose new signature wouldn't fit
is refused, not grown. The output is a pure function of the input bytes:
same input, same output. The signer lives in `src/macho/` beside the brew
applet's re-hasher, which the spike already became.
Found while implementing: the page size is the old signature's, not 4096.
Claude Code is signed with 16 KiB pages; `codesign -s -` re-signs it with
4 KiB pages, a directory four times larger (about 3 MB) that only fits
because `codesign` grows `__LINKEDIT`. With the old page size the new
directory has the same number of slots and fits. Measured on Claude Code
2.1.332: identifier `com.anthropic.claude-code`, 23379 code slots,
`codesign -v --strict` accepts it, two runs give identical bytes, and the
library loads in the agent and in a child it starts.
Alternatives: shell out to `codesign --remove-signature` and `codesign -s -`
(a host tool, refused by the project's rules); vendor `apple-codesign` (a large
dependency for one operation; reconsidered if the spike-derived signer can't
cover a vendor's layout).

**D5. Identity records both digests.** `macos_signature` joins the artifact
declaration, so `object_id` and `recipe_digest` change when it is declared
and don't when it isn't (existing objects keep their ids). The object's
receipt digest covers the re-signed content, as it already covers whatever is
published. The qualification record keeps `artifact_digest` (published) and
gains `object_digest` for an artifact that was re-signed; a row without it
can't qualify a re-signing recipe. This amends `add-agent-packages`'
qualification-record requirement, by an explicit task.

**D6. Said where it's decided.** `agent list` marks such a recipe
`re-signed (ad-hoc)` on that platform. `up` prints one line when it publishes
or uses a re-signed object: what was re-signed, that the vendor's signature
and the hardened runtime were removed, and why. `docs/threat-model.md` names
what the agent process loses (the hardened runtime's protection against code
injection by other processes of the same user, and library validation) and
that the policy is unchanged. `docs/known-gaps.md` gets the measurement and
what a vendor Keychain item does now: keyed to the vendor's team, it no
longer matches the agent, so a host login can't leak into the sandbox.

## Risks / Trade-offs

- [The vendor's identity is gone] → Integrity rests on the published SHA-256,
  checked first, and the re-signed bytes are reproducible, so anyone can
  recompute `object_digest` from the published file.
- [An agent checks its own signature or team id at start] → The measurement
  for each recipe runs the agent; a refusal is a failed probe, and that recipe
  doesn't declare the field.
- [A vendor layout the signer doesn't handle] (multiple architectures,
  unusual linkedit, a signature larger than expected) → Refused, not guessed:
  materialization fails naming the file and the reason.
- [AMFI rejects the result] → Tests run the re-signed binary and check it
  with the host's `codesign -v` (in tests only, never in the product).
- [Less protection inside the agent process] → Disclosed (D6). It's the
  protection a nixpkgs build never had.

## Migration Plan

No user action. A recipe gains the field in a new release; selecting it
changes `recipe_digest`, so a running sandbox keeps its recorded object until
`up --recreate --agent-upgrade`. Rollback: remove the field from the recipe;
the old object id returns.

## Open Questions

- Do the vendor's entitlements matter without the hardened runtime for any
  measured agent (Claude Code's `automation.apple-events` or
  `device.audio-input`)? Answered by running each declared recipe.
- Is a fat binary with both slices needed, or only `arm64` for `macos-arm64`?
  The first recipe is thin.
