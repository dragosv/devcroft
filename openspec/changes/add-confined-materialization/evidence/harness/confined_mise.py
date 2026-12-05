"""Group 0.2 (mise): locked install under a draft materialization policy (Seatbelt)."""
import json, os, subprocess, sys, shutil, pathlib, time
root = pathlib.Path(sys.argv[1]); mise = sys.argv[2]; proxy_py = sys.argv[3]; only = sys.argv[4:]
PORT = 18765
CASES = {
  "http": {'"http:jq"': '{ version = "1.7.1", url = "https://github.com/jqlang/jq/releases/download/jq-1.7.1/jq-macos-arm64" }'},
  "core:node": {"node": '"22.11.0"'},
  "core:go": {"go": '"1.23.4"'},
  "core:python": {"python": '"3.13.1"'},
  "aqua": {'"aqua:BurntSushi/ripgrep"': '"14.1.1"'},
  "github": {'"github:cli/cli"': '"2.62.0"'},
  "conda": {'"conda:jq"': '"1.7.1"'},
  "ubi": {'"ubi:sharkdp/fd"': '"10.2.0"'},
  "spm": {'"spm:nicklockwood/SwiftFormat"': '"0.55.3"'},
  "npm": {"node": '"22.11.0"', '"npm:prettier"': '"3.3.3"'},
  "pipx": {"python": '"3.13.1"', '"pipx:black"': '"24.10.0"'},
  "go": {"go": '"1.23.4"', '"go:github.com/rakyll/hey"': '"v0.1.4"'},
}
VERIFY_OFF = {"MISE_PYTHON_GITHUB_ATTESTATIONS": "false", "MISE_GITHUB_GITHUB_ATTESTATIONS": "false", "MISE_GITHUB_SLSA": "false"}
results = {}
for label, tools in CASES.items():
    if only and label not in only: continue
    d = root / label.replace(":", "_")
    shutil.rmtree(d, ignore_errors=True)
    stage = d / "stage"
    for sub in ["proj", "home", "data", "cache", "state", "config", "tmp", "lockhome"]:
        (stage / sub if sub not in ("proj", "lockhome") else d / sub).mkdir(parents=True)
    (d / "proj/mise.toml").write_text("[tools]\n" + "".join(f"{k} = {v}\n" for k, v in tools.items()))
    (d / "empty.toml").write_text("")
    base = {"PATH": "/usr/bin:/bin", "MISE_COLOR": "0", "MISE_USE_VERSIONS_HOST": "0", "MISE_YES": "1",
            "MISE_GLOBAL_CONFIG_FILE": str(d/"empty.toml"), "MISE_SYSTEM_CONFIG_FILE": str(d/"empty.toml"),
            "MISE_TRUSTED_CONFIG_PATHS": str(d/"proj"), "MISE_CEILING_PATHS": str(d), **VERIFY_OFF}
    # 1. lock on the host, as a user would (not measured as confined).
    lk = subprocess.run([mise, "lock", "--platform", "macos-arm64,linux-arm64"], cwd=d/"proj",
                        env={**base, "HOME": str(d/"lockhome"), "MISE_DATA_DIR": str(d/"lockhome/data"),
                             "MISE_CACHE_DIR": str(d/"lockhome/cache"), "MISE_STATE_DIR": str(d/"lockhome/state")},
                        capture_output=True, text=True, timeout=600)
    if lk.returncode != 0:
        results[label] = {"lock_exit": lk.returncode, "tail": (lk.stdout+lk.stderr)[-400:]}
        print(label, json.dumps(results[label])[:300], flush=True); continue
    # 2. confined install.
    log = d / "proxy.log"
    prox = subprocess.Popen([sys.executable, "-I", proxy_py, str(PORT), str(log)])
    time.sleep(0.5)
    home = os.path.expanduser("~")
    profile = f'''(version 1)
(allow default)
(deny file-write*)
(allow file-write* (subpath "{stage}") (literal "/dev/null") (literal "/dev/tty") (regex #"^/dev/fd/"))
(deny file-read* (subpath "{home}"))
(deny network-outbound)
(allow network-outbound (remote ip "localhost:{PORT}") (remote unix-socket))
(deny mach-lookup (global-name "com.apple.secd") (global-name "com.apple.security.agent"))
'''
    (d / "profile.sb").write_text(profile)
    env = {**base, "HOME": str(stage/"home"), "MISE_DATA_DIR": str(stage/"data"),
           "MISE_INSTALLS_DIR": str(stage/"data/installs"), "MISE_CACHE_DIR": str(stage/"cache"),
           "MISE_STATE_DIR": str(stage/"state"), "MISE_CONFIG_DIR": str(stage/"config"),
           "MISE_TMP_DIR": str(stage/"tmp"), "TMPDIR": str(stage/"tmp"), "MISE_LOCKED": "1",
           "HTTPS_PROXY": f"http://127.0.0.1:{PORT}", "HTTP_PROXY": f"http://127.0.0.1:{PORT}"}
    t0 = time.time()
    try:
        p = subprocess.run(["/usr/bin/sandbox-exec", "-f", str(d/"profile.sb"), mise, "install", "--locked"],
                           cwd=d/"proj", env=env, capture_output=True, text=True, timeout=900)
        code, out = p.returncode, p.stdout + p.stderr
    except subprocess.TimeoutExpired:
        code, out = -1, "timeout"
    took = round(time.time() - t0, 1)
    prox.terminate(); prox.wait()
    hosts = sorted({l.split()[1] for l in log.read_text().splitlines()}) if log.exists() else []
    results[label] = {"install_exit": code, "seconds": took, "hosts": hosts}
    if code != 0: results[label]["tail"] = out[-700:]
    print(label, json.dumps(results[label])[:500], flush=True)
json.dump(results, open(root / ("confined-mise-all" + ("-" + "-".join(only) if only else "") + ".json"), "w"), indent=2)
