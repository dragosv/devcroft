#!/usr/bin/env python3
"""Qualify the virtio-fs project/HOME/TEMP shares of `devcroft up --vm` on macOS ARM64.

Drives the real devcroft CLI against a locally installed bundle (the share-aware
workload guest and the virtio-fs kernel) and records what the guest sees of
host-backed directories: build and small-file time on the share against the
guest's own tmpfs, case-insensitive host names, mode and owner mapping, change
notification, and what reaches the host when the helper is killed mid-write
(`align-vm-runtime-with-native` task 6.4). Diagnostic, not a security audit.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent.parent
BUSYBOX = "/bin/busybox"


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


class Cli:
    def __init__(self, devcroft, home):
        self.devcroft, self.home = devcroft, home

    def run(self, cwd, *args, timeout=600, check=True):
        env = {"PATH": "/usr/bin:/bin", "HOME": str(self.home),
               "XDG_CONFIG_HOME": str(self.home / ".config")}
        started = time.monotonic()
        out = subprocess.run([str(self.devcroft), *args], cwd=cwd, env=env,
                             capture_output=True, text=True, timeout=timeout)
        elapsed = time.monotonic() - started
        if check and out.returncode != 0:
            raise RuntimeError(f"devcroft {' '.join(args)} exited {out.returncode}: {out.stderr}")
        return out, elapsed

    def sh(self, cwd, script, **kw):
        return self.run(cwd, "exec", "--", "/bin/sh", "-c", script, **kw)


def timed(cli, cwd, script, reps):
    samples = []
    for _ in range(reps):
        _, elapsed = cli.sh(cwd, script)
        samples.append(round(elapsed, 3))
    return {"seconds": samples, "median": sorted(samples)[len(samples) // 2]}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--devcroft", type=Path, default=REPO / "target/debug/devcroft")
    p.add_argument("--reps", type=int, default=3)
    p.add_argument("--out", type=Path, default=ROOT / "results/macos-arm64-virtiofs-share-qualification.json")
    args = p.parse_args()
    a = ROOT / "artifacts"
    inputs = {
        "helper": ROOT / "libkrun/target/debug/devcroft-krun-spike",
        "kernel": a / "kernel-virtiofs/Image",
        "initramfs": a / "stage-b-workload-shares/initramfs.cpio",
        "runtime": a / "stage-b-workload-shares/runtime.img",
        "workload": a / "workload/toolchain.img",
    }
    source = a / "workload/xxhash.tar.gz"
    work = Path(tempfile.mkdtemp(prefix="dvfs-", dir="/private/tmp"))
    home = work / "home"
    proj = work / "shareqproj"
    for d in (home / ".config", proj):
        d.mkdir(parents=True)
    proj = proj.resolve()
    (proj / "devcroft.toml").write_text('[sandbox]\nname = "shareqproj"\n\n[env]\nprovider = "nix"\n')
    shutil.copy(source, proj / "xxhash.tar.gz")
    cli = Cli(args.devcroft, home)
    report = {"schema": 1, "date": time.strftime("%Y-%m-%d"), "platform": "macos-arm64-native",
              "qualification": "virtio-fs share behavior through the real `up --vm` path; diagnostic, one host, not an audit",
              "inputs": {k: {"path": str(v), "sha256": sha256(v)} for k, v in inputs.items()},
              "source": {"path": str(source), "sha256": sha256(source)},
              "devcroft": {"path": str(args.devcroft), "sha256": sha256(args.devcroft)},
              "reps": args.reps, "cases": {}}
    cases = report["cases"]
    try:
        cli.run(proj, "runtime", "bundle", "install", "--helper", str(inputs["helper"]),
                "--kernel", str(inputs["kernel"]), "--initramfs", str(inputs["initramfs"]),
                "--runtime", str(inputs["runtime"]), "--workload", str(inputs["workload"]),
                "--version", "share-probe-1")
        up, up_seconds = cli.run(proj, "up", "--vm")
        report["up_seconds"] = round(up_seconds, 3)
        helper_pid = int(re.search(r"helper pid: (\d+)", up.stdout).group(1))

        build = ("rm -rf {d}/b && mkdir -p {d}/b && tar -xzf {src} -C {d}/b && "
                 "PATH=/usr/bin:/bin make -s -C {d}/b/xxHash-0.8.3 -j2 xxhsum >/dev/null")
        src = proj / "xxhash.tar.gz"
        cases["xxhash_build"] = {
            "share": timed(cli, proj, build.format(d=proj, src=src), args.reps),
            "guest_tmpfs": timed(cli, proj, build.format(d="/tmp", src=src), args.reps),
        }
        files = ("rm -rf {d}/f && mkdir -p {d}/f && i=0; while [ $i -lt 2048 ]; do "
                 "echo $i > {d}/f/$i; i=$((i+1)); done; cat {d}/f/* | sha256sum >/dev/null")
        cases["small_files_2048"] = {
            "share": timed(cli, proj, files.format(d=proj), args.reps),
            "guest_tmpfs": timed(cli, proj, files.format(d="/tmp"), args.reps),
        }
        for case in ("xxhash_build", "small_files_2048"):
            c = cases[case]
            c["share_over_tmpfs"] = round(c["share"]["median"] / max(c["guest_tmpfs"]["median"], 1e-6), 2)

        out, _ = cli.sh(proj, "echo upper > Case.txt; echo lower > case.txt; cat Case.txt; "
                              f"{BUSYBOX} ls | grep -ci '^case.txt$'")
        guest = out.stdout.split()
        host_names = sorted(n for n in os.listdir(proj) if n.lower() == "case.txt")
        cases["case_insensitive_host"] = {
            "guest_read_of_Case_txt_after_writing_case_txt": guest[0] if guest else None,
            "guest_entries_matching": int(guest[1]) if len(guest) > 1 else None,
            "host_entries": host_names,
            "host_content": (proj / host_names[0]).read_text().strip() if host_names else None,
        }

        out, _ = cli.sh(proj, f"printf x > mode-file; {BUSYBOX} chmod 750 mode-file; "
                              f"{BUSYBOX} stat -c '%a %u %g' mode-file")
        st = (proj / "mode-file").stat()
        cases["mode_and_owner"] = {
            "guest_stat": out.stdout.strip(),
            "host_mode": oct(st.st_mode & 0o7777),
            "host_uid_is_invoking_user": st.st_uid == os.getuid(),
        }

        # inotify in the guest on a host-made change.
        watch = (f"rm -f notify.log; ({BUSYBOX} timeout 6 {BUSYBOX} inotifyd - {proj}:wcmyd "
                 f"> notify.log 2>&1 &) ; sleep 4; cat notify.log")
        proc = subprocess.Popen([str(args.devcroft), "exec", "--", "/bin/sh", "-c", watch], cwd=proj,
                                env={"PATH": "/usr/bin:/bin", "HOME": str(home),
                                     "XDG_CONFIG_HOME": str(home / ".config")},
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        time.sleep(1.5)
        (proj / "host-made-file").write_text("host\n")
        stdout, stderr = proc.communicate(timeout=30)
        cases["change_notification"] = {
            "host_created_file_reported_in_guest": "host-made-file" in stdout,
            "guest_output": (stdout + stderr).strip()[-400:],
        }

        # Helper killed mid-write: what reached the host.
        cli.sh(proj, "echo synced > synced.txt && sync")
        cli.run(proj, "exec", "--", "/bin/sh", "-c",
                "(i=0; while :; do echo line-$i >> crash.log; i=$((i+1)); done) >/dev/null 2>&1 &")
        time.sleep(1.0)
        os.kill(helper_pid, signal.SIGKILL)
        time.sleep(0.5)
        lines = (proj / "crash.log").read_text().splitlines() if (proj / "crash.log").exists() else []
        cases["helper_sigkill_mid_write"] = {
            "synced_file_on_host": (proj / "synced.txt").read_text() if (proj / "synced.txt").exists() else None,
            "crash_log_lines_on_host": len(lines),
            "crash_log_lines_well_formed": all(re.fullmatch(r"line-\d+", l) for l in lines),
            "crash_log_sequence_contiguous": [int(l.split("-")[1]) for l in lines] == list(range(len(lines))),
        }
        cli.run(proj, "rm", "--yes", check=False)
        report["status"] = "recorded"
    except Exception as e:
        report.update(status="failed", error=str(e))
        cli.run(proj, "rm", "--yes", check=False)
    args.out.write_text(json.dumps(report, indent=1) + "\n")
    print(json.dumps(report, indent=1))
    shutil.rmtree(work, ignore_errors=True)
    raise SystemExit(0 if report["status"] == "recorded" else 1)


if __name__ == "__main__":
    main()
