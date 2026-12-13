## Why

devcroft's macOS exec redirect reaches a process only through
`DYLD_INSERT_LIBRARIES`, and dyld ignores that variable in a binary signed with
the hardened runtime unless it carries
`com.apple.security.cs.allow-dyld-environment-variables`. Claude Code 2.1.332,
as Anthropic publishes it, is such a binary: hardened, team-signed, without that
entitlement. So the redirect doesn't reach the agent, and probably not what it
starts either, and the policy alone decides: a literal `/bin/sh` or
`#!/usr/bin/env` fails with `EPERM`. Vendors choose their own signing, so
waiting for each one to add the entitlement doesn't scale. The owner wants the
redirect in every agent.

## What Changes

- A first, gating measurement: whether a hardened binary without the
  entitlement gets the library, and whether `DYLD_*` survives in its own
  environment and its children's (Claude Code 2.1.332), and the same after an
  ad-hoc re-sign.
- A recipe artifact for macOS MAY declare `macos_signature = "adhoc"`. After its
  published SHA-256 verifies, devcroft replaces the signature of every signable
  Mach-O image in that artifact (executable, dylib, dylinker, bundle) with an
  ad-hoc one without the hardened runtime, before the object is published
  read-only. The vendor's certificate signature, requirements and entitlements
  are dropped. An image already ad-hoc without the runtime (linker-signed) is
  kept as it is.
- The signer is devcroft's own Rust code, grown from `spikes/zerobrew-signer`:
  no host `codesign`, deterministic output (the same input gives the same
  bytes). It handles each slice of a fat file, but agent artifacts stay thin:
  the header check still refuses a universal binary.
- The object's identity records both digests: the published artifact's and the
  re-signed object's receipt. The qualification record carries both, `up`
  refuses an embedded recipe's object whose receipt isn't the measured one,
  and `agent list`, `agent install`, `agent run` and `up` say the object was
  re-signed.
- `docs/threat-model.md` and `docs/known-gaps.md` say what is lost: the
  hardened runtime's protections inside the agent process (for Claude Code,
  which already had `disable-library-validation`, protection against code
  injection by the same user's processes), and the vendor's identity. That a
  vendor Keychain item then no longer matches the agent is inferred, not
  measured.
- The `claude-code` recipe declares it for `macos-arm64`.

## Capabilities

### New Capabilities

- (none)

### Modified Capabilities

- `agent-packages` (`add-agent-packages`): a macOS artifact can be re-signed
  ad-hoc after verification, the object records both digests, and the
  qualification record carries them.

## Impact

- **Code:** `src/agent_package/` (recipe field, materialization step, object
  identity), a Mach-O signer module, `agent list` and `up` output, the
  qualification record schema.
- **Data:** `agents/seed.toml` and the `claude-code` recipe;
  `agents/qualification-record.toml` gains the re-signed digest.
- **Boundary:** none. Seatbelt decides what any process may do. The redirect
  is compatibility (`docs/threat-model.md`), and this change only lets it reach
  more processes. The agent process loses the hardened runtime's protection
  against code injection (and library validation, for a vendor binary that
  still had it; Claude Code 2.1.332 didn't), which matters against other code
  running as the same host user, not against the policy. On macOS every
  sandbox's processes run as that user, so another sandbox's workload counts
  as such code; how much it could do through Seatbelt isn't measured. A
  future per-sandbox user (Mode 2, a design) would narrow that.
- **Other changes:** amends `add-agent-packages`' qualification-record and
  materialization requirements, by an explicit task. `add-claude-agent-recipe`
  1.1's open hardened-runtime note is closed by this change.
- **Dependencies:** `sha2` (already used); no new crate if the spike's parser
  is enough.
