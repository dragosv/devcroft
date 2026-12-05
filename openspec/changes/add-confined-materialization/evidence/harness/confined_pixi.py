"""Group 0.2 (pixi): locked install under a draft materialization policy (Seatbelt)."""
import json, os, subprocess, sys, shutil, pathlib, time

root = pathlib.Path(sys.argv[1]); pixi = sys.argv[2]; proxy_py = sys.argv[3]
src = pathlib.Path(sys.argv[4]); label = sys.argv[5]
flags = sys.argv[6:]
deny_sec = "deny-security" in flags
auth_file = "auth-file" in flags
PORT = 18766

d = root / label
shutil.rmtree(d, ignore_errors=True)
stage = d / "stage"
(stage / "home").mkdir(parents=True)
(stage / "tmp").mkdir()
shutil.copytree(src, stage / "proj", ignore=shutil.ignore_patterns(".pixi"))
log = d / "proxy.log"
prox = subprocess.Popen([sys.executable, "-I", proxy_py, str(PORT), str(log)])
time.sleep(0.5)
home = os.path.expanduser("~")
sec = ('(deny mach-lookup (global-name "com.apple.SecurityServer") (global-name "com.apple.securityd") '
       '(global-name "com.apple.secd") (global-name "com.apple.security.agent"))') if deny_sec else ""
(d / "profile.sb").write_text(f'''(version 1)
(allow default)
(deny file-write*)
(allow file-write* (subpath "{stage}") (literal "/dev/null") (literal "/dev/tty") (regex #"^/dev/fd/"))
(deny file-read* (subpath "{home}"))
(deny network-outbound)
(allow network-outbound (remote ip "localhost:{PORT}") (remote unix-socket))
{sec}
''')
env = {"PATH": "/usr/bin:/bin", "HOME": str(stage / "home"), "PIXI_HOME": str(stage / "home/.pixi"),
       "PIXI_CACHE_DIR": str(stage / "cache"), "RATTLER_CACHE_DIR": str(stage / "cache/rattler"),
       "UV_CACHE_DIR": str(stage / "cache/uv"), "TMPDIR": str(stage / "tmp"), "PIXI_NO_PATH_UPDATE": "1",
       "HTTPS_PROXY": f"http://127.0.0.1:{PORT}", "HTTP_PROXY": f"http://127.0.0.1:{PORT}"}
if auth_file:
    (stage / "auth.json").write_text("{}")
    env["RATTLER_AUTH_FILE"] = str(stage / "auth.json")
t0 = time.time()
p = subprocess.run(["/usr/bin/sandbox-exec", "-f", str(d / "profile.sb"), pixi, "install", "--locked"],
                   cwd=stage / "proj", env=env, capture_output=True, text=True, timeout=900)
prox.terminate()
prox.wait()
hosts = sorted({l.split()[1] for l in log.read_text().splitlines()}) if log.exists() else []
r = {"install_exit": p.returncode, "seconds": round(time.time() - t0, 1), "hosts": hosts,
     "deny_security": deny_sec, "auth_file": auth_file}
if p.returncode:
    r["tail"] = (p.stdout + p.stderr)[-900:]
json.dump(r, open(d / "result.json", "w"), indent=2)
print(label, json.dumps(r)[:900])
