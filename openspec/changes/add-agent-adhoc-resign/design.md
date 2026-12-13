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
the recipe is refused at layer `config`. Every signable Mach-O image the
artifact yields (`MH_EXECUTE`, `MH_DYLIB`, `MH_DYLINKER`, `MH_BUNDLE`) is
re-signed: the single binary, or each such member of an archive. Object files
and other Mach-O types are left alone. An image already signed ad-hoc without
`CS_RUNTIME` and without a CMS blob (what the linker writes for a dylib) is
kept byte for byte: the redirect already reaches it. A declared artifact that
yields neither a re-signed nor a kept image fails materialization.
Alternatives: re-sign every agent's Mach-O by default (silent change to
vendor bytes, rejected); a global user setting (it isn't the user's per-agent
knowledge, and the record couldn't qualify it).

**D3. After verification, before the header check.** The step runs on staged
files, after `download_verified` checked the published SHA-256 and after
extraction, and before `verify_object_headers`, so the header and ABI check
sees the bytes that will run. A failure removes staging and publishes nothing,
like any materialization failure.
Which files are the artifact's is decided per name and per inode: the names
that appear while extracting it, and none of them may be a hard link into an
earlier artifact's file when the two artifacts' `macos_signature` differ.
The signer writes a multiply linked file in place (so all its names keep one
inode), so re-signing such a link would change the other artifact's bytes;
it is refused before anything is modified. A link between artifacts with the
same policy is allowed. For a singly linked file the signer writes a fresh
temporary, created exclusively under a random name, and renames it over the
file; it never truncates or removes a file it didn't create.
The receipt digest covers every mode, so the published object is sealed with
canonical modes (directories and executables `0555`, other files `0444`)
rather than by clearing write bits from whatever the `umask` left: the same
bytes give the same receipt under `022` and `077`. Under `022` the modes,
and so the receipts, are the ones the store already wrote.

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
is refused, not grown, and so is one the in-place rewrite would misdescribe:
an unsigned image, a signature that doesn't end the slice (bytes after it
would be outside the code slots), and an executable without `__TEXT` (no
exec segment to record). Each slice of a fat file is signed on its own, but
`verify_object_headers` still refuses a universal agent artifact, so for
agents the signer only sees thin files. The output is a pure function of
the input bytes:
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
gains `object_digest`, the receipt of the whole re-signed object (one per row,
so per platform object, not per artifact), when any artifact of the recipe on
that platform declares the field; a row without it can't qualify a
re-signing recipe. A digest that is only present proves nothing, so it is
bound where the agent can start. For an embedded recipe that re-signs, one
check (`check_qualified_object`) reads the object's receipt and refuses at
layer `config` unless it equals the `object_digest` of a qualified row for
that recipe, version, platform, launch path and auth mode. `up` runs it after
materializing, before teardown; `agent run` runs it before the agent starts,
both on an object it finds in the store and on one it builds again, since a
keeper can outlive the object (a removed store) and a newer devcroft's
signer can write other bytes under the same `object_id`. A changed signer then fails loudly
instead of running bytes nobody measured. User recipes aren't gated by the
record, as before. This amends `add-agent-packages`' qualification-record
requirement, by an explicit task. Binding `artifact_digest` to the recipe's
own declared SHA-256 is the existing record's concern, outside this change.

**D6. Said where it's decided.** `agent list` marks such a recipe
`re-signed (ad-hoc)` on that platform, on any host, since a recipe lists
every platform it pins. One line names the recipe, says that the vendor's
signature and the hardened runtime were removed, and why. `up` prints it
from the recorded recipe once the sandbox is up: after the keeper started,
and on the already-up path, where nothing is materialized; a failed `up`
doesn't print it. `agent install` prints it when it publishes the
object, and `agent run` when it materializes the object again.
`docs/threat-model.md` names what the agent process loses: the hardened
runtime's protection against code injection by other processes of the same
user, and library validation for a vendor binary that still had it (Claude
Code 2.1.332 already carried `disable-library-validation`, so it loses only
the former). On macOS every sandbox runs as the host user, so that "same
user" includes other sandboxes' workloads; a per-sandbox user (Mode 2, a
design) would narrow it. The policy is unchanged. `docs/known-gaps.md` gets
the measurement and what is observed of the Keychain: in the sandbox Claude
Code ran `/bin/sh -c security find-generic-password … "Claude Code-credentials"`,
and `security` isn't in the sandbox, so the lookup failed before any Keychain
call. That a vendor item, keyed to the vendor's team, no longer matches the
re-signed agent, and whether a direct Keychain call would raise a GUI prompt,
are inferred, not measured.
`--file-only` doesn't change this: it governs the project environment, not
agent objects, and a re-signing recipe is materialized the same way under it.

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
  The first recipe is thin, and agent artifacts stay thin until
  `verify_object_headers` accepts a universal binary; the signer already
  handles fat files.
