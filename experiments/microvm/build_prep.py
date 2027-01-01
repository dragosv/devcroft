#!/usr/bin/env python3
"""Build the VM-mode preparation image and blank store seed in the pinned Linux builder.

`prep.img` holds only the pinned Nix bootstrap archive, the pinned static mise
and pixi (`fixtures/prep-tools-aarch64.json`) and the builder's CA bundle; it never holds a project's tools. `store.seed.img` is an empty ext4
filesystem that `devcroft up --vm` copies per project, mounts at `/nix` in a
preparation VM, fills by resolving the project's own flake, and then attaches
read-only to that project's runtime VM (`align-vm-runtime-with-native` 4.2-4.3).
macOS has no `mkfs.ext4`, so both are made in the same Lima builder as the
kernel. The builder is stopped on success and on failure.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parent
PIN = json.loads((ROOT / "fixtures/nix-bootstrap-aarch64.json").read_text())
TOOLS = json.loads((ROOT / "fixtures/prep-tools-aarch64.json").read_text())["tools"]
REMOTE = "/tmp/devcroft-prep"
SEED_BYTES = 6 * 1024**3


def digest(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def fetch_tool(tool):
    """The pinned release binary, downloaded once and checked on every build."""
    path = ROOT / "artifacts/minimal-inputs" / f"{tool['name']}-{tool['version']}"
    if not path.is_file():
        partial = path.with_suffix(".partial")
        with urllib.request.urlopen(tool["url"]) as src, open(partial, "wb") as dst:
            while chunk := src.read(1 << 20):
                dst.write(chunk)
        partial.rename(path)
    if digest(path) != tool["sha256"]:
        raise RuntimeError(f"{path} does not match fixtures/prep-tools-aarch64.json")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lima-home", type=Path, default=Path("/private/tmp/devcroft-kernel-builder"))
    parser.add_argument("--name", default="kernel-build")
    parser.add_argument("--bootstrap", type=Path, default=ROOT / "artifacts/minimal-inputs/nix-bootstrap.tar.xz")
    parser.add_argument("--out", type=Path, default=ROOT / "artifacts/prep")
    args = parser.parse_args()
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        parser.error("this builder profile requires macOS ARM64")
    if digest(args.bootstrap) != PIN["sha256"]:
        raise RuntimeError("Nix bootstrap archive does not match fixtures/nix-bootstrap-aarch64.json")
    tools = {t["name"]: fetch_tool(t) for t in TOOLS}
    env = dict(os.environ, LIMA_HOME=str(args.lima_home.resolve()))

    def lima(*cmd, capture=False):
        call = ["limactl", *map(str, cmd)]
        return (subprocess.check_output(call, env=env, text=True).strip() if capture
                else subprocess.run(call, env=env, check=True))

    args.out.mkdir(parents=True, exist_ok=True)
    script = tempfile.NamedTemporaryFile("w", suffix=".sh", delete=False)
    script.write(f"""set -eu
rm -rf {REMOTE}/root {REMOTE}/out && mkdir -p {REMOTE}/root/bootstrap {REMOTE}/root/etc/ssl/certs {REMOTE}/out
cp {REMOTE}/nix.tar.xz {REMOTE}/root/bootstrap/nix.tar.xz
mkdir -p {REMOTE}/root/bootstrap/nix
tar -xJf {REMOTE}/nix.tar.xz --strip-components=1 -C {REMOTE}/root/bootstrap/nix
cp /etc/ssl/certs/ca-certificates.crt {REMOTE}/root/etc/ssl/certs/ca-bundle.crt
mkdir -p {REMOTE}/root/bin
for tool in {" ".join(tools)}; do install -m 0755 {REMOTE}/$tool {REMOTE}/root/bin/$tool; done
truncate -s 1G {REMOTE}/out/prep.img
mkfs.ext4 -F -q -m 0 -O ^orphan_file -U d31c0005-0000-4000-8000-000000000005 -d {REMOTE}/root {REMOTE}/out/prep.img
truncate -s {SEED_BYTES} {REMOTE}/out/store.seed.img
mkfs.ext4 -F -q -m 0 -O ^orphan_file -E lazy_itable_init=1,lazy_journal_init=1 -U d31c0006-0000-4000-8000-000000000006 {REMOTE}/out/store.seed.img
e2fsck -fn {REMOTE}/out/prep.img >/dev/null
e2fsck -fn {REMOTE}/out/store.seed.img >/dev/null
cd {REMOTE}/out && tar -Scf images.tar prep.img store.seed.img
sha256sum {REMOTE}/root/etc/ssl/certs/ca-bundle.crt | cut -d' ' -f1 > ca.sha256
apk info -v ca-certificates-bundle e2fsprogs > packages.txt 2>/dev/null || true
""")
    script.close()
    try:
        if (args.lima_home / args.name / "lima.yaml").exists():
            lima("start", "--tty=false", args.name)
        else:
            lima("start", "--tty=false", f"--name={args.name}", ROOT / "kernel/builder.yaml")
        lima("shell", args.name, "sudo", "apk", "add", "--no-cache", "e2fsprogs", "ca-certificates-bundle", "tar")
        lima("shell", args.name, "mkdir", "-p", REMOTE)
        lima("copy", args.bootstrap, f"{args.name}:{REMOTE}/nix.tar.xz")
        for name, path in tools.items():
            lima("copy", path, f"{args.name}:{REMOTE}/{name}")
        lima("copy", script.name, f"{args.name}:{REMOTE}/build.sh")
        lima("shell", args.name, "sh", f"{REMOTE}/build.sh")
        for name in ("images.tar", "ca.sha256", "packages.txt"):
            lima("copy", f"{args.name}:{REMOTE}/out/{name}", args.out / name)
        subprocess.run(["tar", "-xSf", str(args.out / "images.tar"), "-C", str(args.out)], check=True)
        (args.out / "images.tar").unlink()
        receipt = {"schema": 1, "builder": args.name,
                   "builder_image": "alpine-3.23.3-aarch64-uefi-cloudinit-r0",
                   "bootstrap": {**PIN, "archive_sha256": digest(args.bootstrap)},
                   "tools": TOOLS,
                   "ca_bundle_sha256": (args.out / "ca.sha256").read_text().strip(),
                   "builder_packages": (args.out / "packages.txt").read_text().splitlines(),
                   "store_seed_bytes": SEED_BYTES,
                   "contents": "prep.img: bootstrap/nix.tar.xz, the same archive unpacked at bootstrap/nix (the guest busybox has no xz), bin/mise, bin/pixi, and etc/ssl/certs/ca-bundle.crt; store.seed.img: empty ext4",
                   "build_script_sha256": digest(Path(__file__))}
        for name in ("prep.img", "store.seed.img"):
            f = args.out / name
            receipt[name] = {"sha256": digest(f), "bytes": f.stat().st_size,
                             "allocated_bytes": f.stat().st_blocks * 512}
        (args.out / "build.json").write_text(json.dumps(receipt, indent=2) + "\n")
        print(json.dumps(receipt, indent=2))
    finally:
        os.unlink(script.name)
        if (args.lima_home / args.name / "ha.pid").exists():
            lima("stop", args.name)


if __name__ == "__main__":
    main()
