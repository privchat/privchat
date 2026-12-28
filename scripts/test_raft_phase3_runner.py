"""Check release sequencing and failure handling without compiling or starting services."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class Phase3Runner(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.repo = root/"privchat"
        for name in ("privchat", "privchat-sdk", "msgtrans", "privchat-protocol"):
            subprocess.run(["git", "init", "-q", root/name], check=True)
            (root/name/"source.rs").touch()
        (root/"privchat-sdk/scripts").mkdir()
        (root/"privchat-sdk/scripts/restart-fault-proxy.py").touch()
        scripts = self.repo/"scripts"
        scripts.mkdir()
        for source in Path(__file__).parent.iterdir():
            if source.suffix in (".py", ".sh"):
                (scripts/source.name).touch()
        shutil.copyfile(Path(__file__).with_name("raft-phase3.sh"), scripts/"raft-phase3.sh")
        self.profile = "phase3-20261228165802"
        self.out = self.repo/".artifacts"/self.profile
        tools = root/"bin"
        tools.mkdir()
        self.env = dict(os.environ, PATH=str(tools)+":"+os.environ["PATH"])
        self.env.pop("PYTHONOPTIMIZE", None)
        for cmd, code in {
            "cargo": """
            d=target/$PRIVCHAT_CAPACITY_BUILD/release
            mkdir -p "$d/examples"
            if [[ $PWD == */privchat-sdk ]]; then
                touch "$d/examples/accounts"
            else
                touch "$d"/{privchat,privchat-msg,privchat-gate,examples/capacity_ping,examples/raft_native_probe}
            fi""",
            "python3": """
            if [[ $1 == scripts/raft_fault_release.py ]]; then
                if [[ ${FAIL:-} == exit ]]; then exit 5; fi
                if [[ ${FAIL:-} == change ]]; then echo edit >>scripts/gate_capacity.py; fi
            fi""",
        }.items():
            (tools/cmd).write_text("#!/bin/bash\nset -eu\n"+code)
            (tools/cmd).chmod(0o700)

    def invoke(self, action):
        return subprocess.run(["bash", "scripts/raft-phase3.sh", action, self.profile],
                              cwd=self.repo, env=self.env, capture_output=True)

    def test_success_and_tampered_sdk(self):
        result = self.invoke("preflight")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines(),
                         "frozen timeout native faults recovery archive migrate capacity pool smoke routed-smoke passed".split())
        self.assertEqual(self.invoke("verify-inputs").returncode, 0)
        (self.repo.parent/"privchat-sdk/target"/self.profile/"release/examples/accounts").write_text("edit")
        self.assertNotEqual(self.invoke("verify-inputs").returncode, 0)
        self.assertNotEqual(self.invoke("preflight").returncode, 0)

    def test_no_pass_after_failing_stage(self):
        self.env["FAIL"] = "exit"
        self.assertEqual(self.invoke("preflight").returncode, 5)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines()[-1], "faults")

    def test_no_pass_after_fixture_change(self):
        self.env["FAIL"] = "change"
        self.assertNotEqual(self.invoke("preflight").returncode, 0)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines()[-1], "faults")
