# Use the packaged agent from one editor

## Why

A developer who already has the agent working in a terminal should be able to open the same project from a GUI editor, edit a file and run its test.

## What Changes

Expose the first qualified agent’s native ACP endpoint on a sandbox that is already running, and print a working setup snippet for one editor. `agent acp` never starts a sandbox. When the sandbox is down or still being prepared, it fails at once on `stderr` with the exact command to run. Closing the editor ends the processes of its conversation (the session’s process group) and leaves project services and other conversations running. Stopping the sandbox ends the rest where the backend can guarantee it, and the docs say per platform whether a process that detached itself can outlive `down`.

This is part of the 1.0 release in this attach-only form (owner decision, 2026-11-27). Starting a sandbox from the editor is a later change. That change needs a single-flight preparation protocol keyed by generation, which this one does not have to define.

**Depends on** [the interactive agent](../add-agent-packages/proposal.md). Qualify one editor using the operating system’s GUI launcher.

## Capabilities

### Modified Capabilities

- `agent-packages` covers ACP attachment, transport and cleanup.
- `cli` adds editor configuration and handshake diagnostics.

## Impact

Changes affect the host agent CLI and session cleanup. The credential command that lets `up` run without an exported key lives in [agent packages](../add-agent-packages/proposal.md). This delivery uses the existing native recipe.
