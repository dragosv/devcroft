{ pkgs, ... }:

{
  # The agent, from the closure: pinned by devenv.lock, reproducible, and
  # declared here rather than installed by hand inside the sandbox.
  #
  # git is for the agent's own shell tool. devenv's environment already
  # supplies bash, coreutils, findutils, grep, sed and awk (measured
  # 2026-11-28), and the host's tools are denied inside the sandbox.
  packages = [
    pkgs.claude-code
    pkgs.git
  ];

  # Claude Code creates `/tmp/claude-<uid>` by that fixed path. On macOS the
  # host's /tmp isn't shared and devcroft's /tmp redirect doesn't reach
  # Bun's mkdir, so the agent stopped there (measured 2026-12-06). devcroft
  # runs this inside the sandbox, where TMPDIR is the sandbox's own, and
  # every session inherits the result. Harmless on Linux, where TMPDIR is
  # the sandbox's own too.
  enterShell = ''
    export CLAUDE_CODE_TMPDIR="$TMPDIR"
  '';
}
