{ pkgs, ... }:

{
  # The agent, from the closure (pinned by devenv.lock), and git for its shell
  # tool. devenv's environment already supplies bash, coreutils, findutils,
  # grep, sed and awk (measured 2026-11-28), and the host's tools are denied
  # inside the sandbox.
  packages = [
    pkgs.antigravity-cli
    pkgs.git
  ];

  # API-key mode is a setting, not an environment variable: without
  # `modelProvider = "gemini"` agy ignores GEMINI_API_KEY and starts a
  # browser sign-in instead (measured). Written into the sandbox's own
  # home, inside the sandbox, never into yours.
  enterShell = ''
    mkdir -p "$HOME/.gemini/antigravity-cli"
    settings="$HOME/.gemini/antigravity-cli/settings.json"
    [ -e "$settings" ] || echo '{"modelProvider":"gemini"}' > "$settings"
  '';
}
