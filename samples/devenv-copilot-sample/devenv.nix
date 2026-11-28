{ pkgs, ... }:

{
  # The agent, from the closure (pinned by devenv.lock), and git for its shell
  # tool. devenv's environment already supplies bash, coreutils, findutils,
  # grep, sed and awk (measured 2026-11-28), and the host's tools are denied
  # inside the sandbox.
  packages = [
    pkgs.github-copilot-cli
    pkgs.git
  ];
}
