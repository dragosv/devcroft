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
}
