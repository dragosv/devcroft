"""Group 0.1 (mise): what `mise lock` pins per backend."""
import json, os, subprocess, sys, shutil, tomllib, pathlib
root = pathlib.Path(sys.argv[1]); mise = sys.argv[2]
TOOLS = {
  "core:node": ('node', '"22.11.0"'),
  "core:python": ('python', '"3.12.7"'),
  "core:go": ('go', '"1.23.4"'),
  "aqua": ('"aqua:BurntSushi/ripgrep"', '"14.1.1"'),
  "github": ('"github:jqlang/jq"', '"1.7.1"'),
  "ubi": ('"ubi:sharkdp/fd"', '"10.2.0"'),
  "conda": ('"conda:jq"', '"1.7.1"'),
  "registry-bare": ('ripgrep', '"14.1.1"'),
  "cargo": ('"cargo:hyperfine"', '"1.19.0"'),
  "npm": ('"npm:prettier"', '"3.3.3"'),
  "pipx": ('"pipx:black"', '"24.10.0"'),
  "go": ('"go:github.com/rakyll/hey"', '"v0.1.4"'),
  "gem": ('"gem:rake"', '"13.2.1"'),
  "asdf": ('"asdf:mise-plugins/mise-shellcheck"', '"0.10.0"'),
  "vfox": ('"vfox:version-fox/vfox-nodejs"', '"22.11.0"'),
}
results = {}
for label, (key, ver) in TOOLS.items():
    d = root / label.replace(":", "_")
    shutil.rmtree(d, ignore_errors=True)
    for sub in ["proj", "home", "data", "cache", "state", "config", "tmp"]:
        (d / sub).mkdir(parents=True)
    (d / "proj/mise.toml").write_text(f"[tools]\n{key} = {ver}\n")
    (d / "empty.toml").write_text("")
    env = {"PATH": "/usr/bin:/bin", "HOME": str(d/"home"), "MISE_DATA_DIR": str(d/"data"),
           "MISE_CACHE_DIR": str(d/"cache"), "MISE_STATE_DIR": str(d/"state"),
           "MISE_CONFIG_DIR": str(d/"config"), "MISE_TMP_DIR": str(d/"tmp"),
           "MISE_GLOBAL_CONFIG_FILE": str(d/"empty.toml"), "MISE_SYSTEM_CONFIG_FILE": str(d/"empty.toml"),
           "MISE_TRUSTED_CONFIG_PATHS": str(d/"proj"), "MISE_CEILING_PATHS": str(d),
           "MISE_COLOR": "0", "MISE_USE_VERSIONS_HOST": "0", "MISE_YES": "1"}
    try:
        p = subprocess.run([mise, "lock", "--platform", "macos-arm64,linux-arm64"], cwd=d/"proj",
                           env=env, capture_output=True, text=True, timeout=300)
        out = (p.stdout + p.stderr)[-600:]
        code = p.returncode
    except subprocess.TimeoutExpired:
        out, code = "timeout", -1
    lock = d / "proj/mise.lock"
    entry = None
    if lock.exists():
        data = tomllib.loads(lock.read_text())
        tools = data.get("tools", {})
        entry = next(iter(tools.values()), None)
    summary = {"exit": code}
    if entry is None:
        summary["lock"] = "none"; summary["tail"] = out
    else:
        e = entry[0] if isinstance(entry, list) else entry
        plats = {k[len("platforms."):] if k.startswith("platforms.") else k: v
                 for k, v in e.items() if k.startswith("platforms")}
        if "platforms" in e and isinstance(e["platforms"], dict):
            plats.update(e["platforms"])
        summary.update(backend=e.get("backend"), version=e.get("version"),
                       platforms={k: sorted(v.keys()) if isinstance(v, dict) else v for k, v in plats.items()},
                       hosts=sorted({v["url"].split("/")[2] for v in plats.values()
                                     if isinstance(v, dict) and "url" in v}))
        if code != 0: summary["tail"] = out
    results[label] = summary
    print(label, json.dumps(summary)[:400], flush=True)
json.dump(results, open(root / "mise-lock-results.json", "w"), indent=2)
