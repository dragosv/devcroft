#!/usr/bin/env python3
"""Build an unprivileged, deterministic Stage-A initramfs using an installed Zig.

The kernel is a separate pinned input. No host project tooling is copied in.
"""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess

ROOT = Path(__file__).resolve().parent


def entry(out, name, data=b"", mode=stat.S_IFDIR | 0o755, ino=1, major=0, minor=0):
    encoded = name.encode() + b"\0"
    fields = [ino, mode, 0, 0, 1, 0, len(data), 0, 0, major, minor, len(encoded), 0]
    out.write(b"070701" + b"".join(f"{x:08x}".encode() for x in fields))
    out.write(encoded)
    out.write(b"\0" * (-out.tell() % 4))
    out.write(data)
    out.write(b"\0" * (-out.tell() % 4))


def runtime_names():
    """The native runtime's utilities and the base names, read from the Rust
    source the guest runtime is built from, so the lists cannot drift."""
    import re
    repo = ROOT.parent.parent
    applets = re.findall(r'\(a_\w+, uu_\w+, "([a-z]+)"\)', (repo / "src/runtime/applets.rs").read_text())
    names_src = (repo / "src/runtime/names.rs").read_text()
    block = names_src[names_src.index("pub const BASE_NAMES"):]
    block = block[:block.index("];")]
    base = re.findall(r'"([a-z]+)"', block)
    return applets + ["sh"], base


def build(out_dir, arch, zig, keeper=None, busybox=None, workload=False, nix=False, adaptable=False, setup=False, agents=False, pid1_exit_probe=False,
          setup_fault_probe=False, remote_ssh=False, cache_boundary_probe=False, runtime=None):
    if nix and not workload:
        raise ValueError('Nix fixture requires the workload block devices')
    if pid1_exit_probe and (not keeper or not nix or agents or adaptable):
        raise ValueError('PID 1 exit injection requires a separate Nix keeper fault fixture')
    if setup_fault_probe and (not keeper or not workload or not adaptable or not setup or nix or agents or pid1_exit_probe):
        raise ValueError('setup interruption stalls require a separate setup-window fault fixture')
    if cache_boundary_probe and (not keeper or not workload or nix or adaptable or setup or agents
                                 or pid1_exit_probe or setup_fault_probe or remote_ssh):
        raise ValueError('cache boundary hook requires a separate ordinary Alpine keeper/workload fixture')
    out_dir.mkdir(parents=True, exist_ok=True)
    init = out_dir / "init"
    env = dict(os.environ, ZIG_GLOBAL_CACHE_DIR=str(ROOT / ".zig-cache"))
    command = [zig, "cc", "-target", f"{arch}-linux-musl", "-static", "-O2",
               "-Wall", "-Wextra", "-Werror", str(ROOT / "guest/init.c"), "-o", str(init)]
    if keeper:
        command.append("-DENABLE_KEEPER=1")
    if workload:
        command.append("-DENABLE_WORKLOAD=1")
    if pid1_exit_probe:
        command.append('-DENABLE_PID1_EXIT_PROBE=1')
    if cache_boundary_probe:
        command.append('-DENABLE_CACHE_BOUNDARY_PROBE=1')
    if remote_ssh and nix:
        command.append('-DENABLE_REMOTE_SSH_FIXTURE=1')
    if agents:
        if not nix or not keeper:
            raise ValueError('agent probe requires the isolated Nix keeper fixture')
        command.append('-DENABLE_AGENT_PROBE=1')
    recipe_hash = None
    if adaptable:
        if not workload or not keeper or nix:
            raise ValueError('adaptable fixture requires its own keeper/workload guest')
        from adaptable.recipe import encoded, load
        recipe = load(ROOT / 'fixtures/adaptable-recipe-aarch64.json')
        recipe_hash = hashlib.sha256(encoded(recipe)).hexdigest()
        header = out_dir / 'setup_recipe.h'
        packages = ', '.join(json.dumps('/toolchain/adaptable/apks/' + item['file']) for item in recipe['packages'])
        header.write_text('#define SETUP_RECIPE_HASH ' + json.dumps(recipe_hash) + '\n#define SETUP_PACKAGES ' + packages + '\n')
        command.extend(['-DENABLE_ADAPTABLE=1', '-include', str(header)])
        if setup:
            command.append('-DENABLE_SETUP_WINDOW=1')
        if setup_fault_probe:
            command.append('-DENABLE_SETUP_FAULT_PROBE=1')
    elif setup:
        raise ValueError('setup window requires the adaptable fixture')
    subprocess.run(command, check=True, env=env)
    archive = io.BytesIO()
    for ino, name in enumerate(["dev", "proc", "sys", "run", "tmp"], 1):
        entry(archive, name, ino=ino)
    entry(archive, "dev/console", mode=stat.S_IFCHR | 0o600, ino=6, major=5, minor=1)
    entry(archive, "init", init.read_bytes(), stat.S_IFREG | 0o755, ino=7)
    if keeper:
        for ino, name in enumerate(["bin", "workspace", "home", "home/devcroft", "private"], 8):
            entry(archive, name, ino=ino)
        entry(archive, "guest-keeper", keeper.read_bytes(), stat.S_IFREG | 0o755, ino=13)
        entry(archive, "bin/busybox", busybox.read_bytes(), stat.S_IFREG | 0o755, ino=14)
        busybox_links = ["sh", "cat", "sleep", "printf", "stty", "env", "test", "wc", "head", "kill", "mkdir", "rm", "nc", "cp", "find", "sha256sum", "sort", "xargs", "grep", "cmp", "tr", "sync", "uname", "sed", "awk", "ln", "mv", "install", "tar", "cut", "tail"]
        if runtime:
            # devcroft's runtime replaces busybox for every base name it has;
            # a base name it lacks is absent, as natively, unless the
            # environment supplies it. Other busybox applets stay.
            provided, base = runtime_names()
            busybox_links = [n for n in busybox_links if n not in base]
            entry(archive, "guest-runtime", runtime.read_bytes(), stat.S_IFREG | 0o755, ino=200)
            entry(archive, "runtime", ino=201)
            for ino, name in enumerate(provided, 202):
                entry(archive, f"runtime/{name}", b"/guest-runtime", stat.S_IFLNK | 0o777, ino=ino)
            for ino, name in enumerate(provided, 302):
                entry(archive, f"bin/{name}", f"/runtime/{name}".encode(), stat.S_IFLNK | 0o777, ino=ino)
        for ino, name in enumerate(busybox_links, 50):
            entry(archive, f"bin/{name}", b"busybox", stat.S_IFLNK | 0o777, ino=ino)
        entry(archive, "private/credential", b"guest-private-sentinel\n", stat.S_IFREG | 0o600, ino=30)
        entry(archive, "bin/readonly-data", b"runtime-read-control\n", stat.S_IFREG | 0o644, ino=32)
        if workload:
            entry(archive, "toolchain", ino=100)
            for ino, name in enumerate(["usr", "lib", "etc"], 101):
                target = f'private-base/rootfs/{name}' if adaptable else f'toolchain/{name}'
                entry(archive, name, target.encode(), stat.S_IFLNK | 0o777, ino=ino)
            if adaptable:
                entry(archive, 'private-base', ino=108)
            if nix:
                entry(archive, "nix", b"toolchain/nix", stat.S_IFLNK | 0o777, ino=105)
            if agents:
                entry(archive, 'agent-api-hosts', b'127.0.0.1 localhost api.openai.com api.anthropic.com\n::1 localhost\n',
                      stat.S_IFREG | 0o444, ino=109)
    entry(archive, "TRAILER!!!", mode=0, ino=31)
    path = out_dir / "initramfs.cpio"
    path.write_bytes(archive.getvalue())
    runtime = out_dir / "runtime.img"
    with runtime.open("wb") as f:
        f.write(b"DEVCROFT_RUNTIME_V1\0")
        f.truncate(16 * 1024 * 1024)
    result = {"schema": 1, "arch": arch, "fixture": "stage-a-raw-disks",
              "zig_version": subprocess.check_output([zig, "version"], text=True).strip(),
              "source_sha256": hashlib.sha256((ROOT / "guest/init.c").read_bytes()).hexdigest()}
    result['shutdown_receipt_schema'] = 1
    if cache_boundary_probe:
        result['cache_boundary_probe_schema'] = 1
    if pid1_exit_probe:
        result['pid1_exit_probe'] = True
        result['pid1_exit_probe_schema'] = 2
    if runtime:
        result["runtime"] = {"binary_sha256": hashlib.sha256(runtime.read_bytes()).hexdigest(),
                             "names": runtime_names()[0]}
    if keeper:
        result.update(fixture="stage-b-real-keeper", nono="0.77.0",
                      keeper_sha256=hashlib.sha256(keeper.read_bytes()).hexdigest(),
                      busybox_sha256=hashlib.sha256(busybox.read_bytes()).hexdigest())
    if workload:
        result.update(fixture="stage-b-xxhash-redis-ext4", workload=True)
    if nix:
        result.update(fixture="stage-b-nix-closure-ext4", nix=True)
    if agents:
        result.update(fixture='stage-b-real-agent-tls-probe', agents=True)
    if adaptable:
        result.update(fixture='stage-c-private-adaptable-base', adaptable=True,
                      setup_window=setup, setup_recipe_sha256=recipe_hash)
        if setup_fault_probe:
            result['setup_fault_probe'] = True
            result['setup_storage_schema'] = 1
    for key, file in [("initramfs", path), ("runtime", runtime)]:
        result[key] = {"path": str(file.resolve()), "sha256": hashlib.sha256(file.read_bytes()).hexdigest()}
    (out_dir / "guest.json").write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=ROOT / "artifacts/stage-a")
    parser.add_argument("--arch", choices=["aarch64", "x86_64"], default="aarch64")
    parser.add_argument("--zig", default=shutil.which("zig"))
    args = parser.parse_args()
    if not args.zig:
        parser.error("an installed Zig compiler is required")
    build(args.out.resolve(), args.arch, args.zig)
