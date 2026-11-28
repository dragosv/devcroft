"""Exercise the compiled helper's fail-closed launch interface, without a VM."""
import copy
import fcntl
import hashlib
import json
import os
import platform
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent
HELPER = ROOT / "libkrun/target/debug/devcroft-krun-spike"


class LaunchValidation(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not HELPER.is_file():
            raise RuntimeError("build the libkrun helper before running these tests")

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.instance = self.root / "instance"
        self.instance.mkdir(mode=0o700)
        self.cfg = {"schema": 1, "vcpus": 1, "memory_mib": 256,
                    "instance_dir": str(self.instance), "state": str(self.instance / "state.img")}
        Path(self.cfg["state"]).write_bytes(b"\0" * 8192)
        for key in ("kernel", "initramfs", "runtime"):
            file = self.root / key
            file.write_bytes((key + "-fixture").encode())
            self.cfg[key] = {"path": str(file), "sha256": hashlib.sha256(file.read_bytes()).hexdigest()}

    def check(self, cfg=None, raw=None):
        launch = self.root / "launch.json"
        launch.write_bytes(raw if raw is not None else json.dumps(cfg or self.cfg).encode())
        launch.chmod(0o600)
        return subprocess.run([str(HELPER), "check", str(launch)], capture_output=True, text=True,
                              env={"PATH": "/usr/bin:/bin"}, timeout=5)

    def test_valid_inputs_are_not_runtime_qualification(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        info = json.loads(result.stdout)
        self.assertFalse(info["nic"])
        self.assertFalse(info["tsi"])
        self.assertEqual(info["qualification"], "not-run")

    def test_provenance_identifies_the_reviewed_patch(self):
        result = subprocess.run([str(HELPER), "provenance"], capture_output=True,
                                text=True, check=True, timeout=5)
        info = json.loads(result.stdout)
        self.assertEqual(info["revision"], "6151710f4ea627cf0e5dbce78e4192fb4d64c2e9")
        patch = ROOT / "patches/libkrun-vsock-host-half-close.patch"
        self.assertEqual(info["patch_sha256"], hashlib.sha256(patch.read_bytes()).hexdigest())

    def test_provenance_identifies_the_backpressure_patch(self):
        info = json.loads(subprocess.check_output([str(HELPER), 'provenance'], timeout=5))
        patch = ROOT / 'patches/libkrun-vsock-host-backpressure.patch'
        self.assertEqual(info['vsock_backpressure_patch_sha256'], hashlib.sha256(patch.read_bytes()).hexdigest())

    def test_provenance_identifies_the_hardening_patch(self):
        info = json.loads(subprocess.check_output([str(HELPER), 'provenance'], timeout=5))
        patch = ROOT / 'patches/libkrun-vsock-hardening.patch'
        self.assertEqual(info['vsock_hardening_patch_sha256'], hashlib.sha256(patch.read_bytes()).hexdigest())

    def test_corrupted_input_is_refused(self):
        Path(self.cfg["kernel"]["path"]).write_bytes(b"different-content")
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA-256 mismatch", result.stderr)

    def test_macos_reset_semantics_require_the_reviewed_backend_patch(self):
        if platform.system() != 'Darwin' or platform.machine() != 'arm64':
            self.skipTest('macOS ARM64 backend seam only')
        info = json.loads(subprocess.check_output([str(HELPER), 'provenance'], timeout=5))
        patch = ROOT / 'patches/libkrun-macos-reset-exit.patch'
        self.assertEqual(info['macos_reset_exit_patch_sha256'], hashlib.sha256(patch.read_bytes()).hexdigest())
        self.assertEqual(info['macos_stop_semantics'], 'psci-system-off=0,system-reset=1')

    def test_unknown_network_switch_is_refused(self):
        cfg = copy.deepcopy(self.cfg)
        cfg["network"] = True
        self.assertIn("unknown field", self.check(cfg).stderr)

    def test_state_cannot_alias_an_input(self):
        cfg = copy.deepcopy(self.cfg)
        cfg["kernel"] = {"path": cfg["state"],
                         "sha256": hashlib.sha256(Path(cfg["state"]).read_bytes()).hexdigest()}
        self.assertIn("aliases an immutable input", self.check(cfg).stderr)

    def test_shared_instance_directory_is_refused(self):
        self.instance.chmod(0o755)
        self.assertIn("mode 0700", self.check().stderr)

    def test_immutable_image_inside_writable_scope_is_refused(self):
        cfg = copy.deepcopy(self.cfg)
        file = self.instance / "runtime.img"
        file.write_bytes(b"immutable-fixture")
        cfg["runtime"] = {"path": str(file), "sha256": hashlib.sha256(file.read_bytes()).hexdigest()}
        self.assertIn("outside the writable instance", self.check(cfg).stderr)

    def test_resource_budgets_are_bounded(self):
        for key, value in (("vcpus", 0), ("vcpus", 9), ("memory_mib", 0), ("memory_mib", 4097)):
            with self.subTest(key=key, value=value):
                cfg = copy.deepcopy(self.cfg)
                cfg[key] = value
                self.assertIn("1..8 vCPUs", self.check(cfg).stderr)

    def test_oversized_record_is_refused(self):
        self.assertIn("exceeds 64 KiB", self.check(raw=b" " * 65537).stderr)

    def record_check(self, path):
        return subprocess.run([str(HELPER), "check", str(path)], capture_output=True,
                              text=True, env={"PATH": "/usr/bin:/bin"}, timeout=5)

    def test_launch_record_cannot_be_in_vmm_writable_directory(self):
        path = self.instance / "launch.json"
        path.write_text(json.dumps(self.cfg))
        path.chmod(0o600)
        self.assertIn("outside the writable instance", self.record_check(path).stderr)

    def test_controller_record_must_not_be_hardlinked_into_runtime(self):
        self.assertEqual(self.check().returncode, 0)
        record = self.root / "launch.json"
        os.link(record, self.instance / "launch-alias")
        self.assertIn("singly linked", self.record_check(record).stderr)

    def test_writable_runtime_symlink_cannot_select_controller_record(self):
        self.assertEqual(self.check().returncode, 0)
        alias = self.instance / "launch.json"
        alias.symlink_to(self.root / "launch.json")
        self.assertIn("absolute canonical path", self.record_check(alias).stderr)

    def test_controller_record_and_directory_must_be_private(self):
        self.assertEqual(self.check().returncode, 0)
        record = self.root / "launch.json"
        record.chmod(0o644)
        self.assertIn("must be private", self.record_check(record).stderr)
        record.chmod(0o600)
        self.root.chmod(0o755)
        self.assertIn("private controller directory", self.record_check(record).stderr)

    def test_stale_endpoints_and_dangling_links_are_refused(self):
        for name in ("control.sock", "keeper.sock", "ssh.sock"):
            with self.subTest(endpoint=name):
                path = self.instance / name
                path.symlink_to(self.instance / "missing-target")
                try:
                    self.assertIn("socket is occupied", self.check().stderr)
                finally:
                    path.unlink()

    def workload_config(self):
        cfg = copy.deepcopy(self.cfg)
        image = self.root / "toolchain.img"
        image.write_bytes(b"immutable-tools" + b"\0" * 8192)
        cfg["workload"] = {"path": str(image), "sha256": hashlib.sha256(image.read_bytes()).hexdigest()}
        cfg["data"] = str(self.instance / "data.img")
        Path(cfg["data"]).write_bytes(b"\0" * 8192)
        return cfg

    def test_a_data_disk_needs_a_workload_but_not_the_reverse(self):
        # VM mode shares the project, so a toolchain needs no private data disk.
        cfg = self.workload_config()
        workload_only = copy.deepcopy(cfg)
        del workload_only["data"]
        self.assertEqual(self.check(workload_only).returncode, 0, self.check(workload_only).stderr)
        data_only = copy.deepcopy(cfg)
        del data_only["workload"]
        self.assertIn("needs a workload image", self.check(data_only).stderr)

    def test_toolchain_content_is_hash_checked(self):
        cfg = self.workload_config()
        self.assertEqual(self.check(cfg).returncode, 0)
        Path(cfg["workload"]["path"]).write_bytes(b"changed")
        self.assertIn("SHA-256 mismatch", self.check(cfg).stderr)

    def test_data_cannot_alias_bootstrap_state(self):
        cfg = self.workload_config()
        cfg["data"] = cfg["state"]
        self.assertIn("aliases state", self.check(cfg).stderr)

    def test_data_cannot_escape_instance_directory(self):
        cfg = self.workload_config()
        disk = self.root / "outside-data.img"
        disk.write_bytes(b"\0" * 8192)
        cfg["data"] = str(disk)
        self.assertIn("directly inside", self.check(cfg).stderr)

    def test_data_already_in_use_is_refused_before_confinement_or_boot(self):
        cfg = self.workload_config()
        launch = self.root / "launch.json"
        launch.write_text(json.dumps(cfg))
        launch.chmod(0o600)
        with Path(cfg["data"]).open("r+b") as disk:
            fcntl.flock(disk, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = subprocess.run([str(HELPER), "run", str(launch)], capture_output=True,
                                    text=True, env={"PATH": "/usr/bin:/bin"}, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("private disk is already in use", result.stderr)

    def test_hvi_provenance_identifies_the_reviewed_patches(self):
        hvi_helper = ROOT / "hvi/target/debug/devcroft-hvi-spike"
        if not hvi_helper.is_file():
            self.skipTest("hvi helper not built")
        info = json.loads(subprocess.check_output([str(hvi_helper), "provenance"], timeout=5))
        self.assertEqual(info["adapter"], "hvi")
        self.assertEqual(info["revision"], "351d1a15728e998486232e4815ba075a22e44f56")
        expected = [
            {
                "file": "hvi-vsock-fixed-ports.patch",
                "sha256": hashlib.sha256((ROOT / "patches/hvi-vsock-fixed-ports.patch").read_bytes()).hexdigest(),
            },
            {
                "file": "hvi-vsock-pending-bound.patch",
                "sha256": hashlib.sha256((ROOT / "patches/hvi-vsock-pending-bound.patch").read_bytes()).hexdigest(),
            },
        ]
        self.assertEqual(info["patches"], expected)


if __name__ == "__main__":
    unittest.main()
