"""Check the dependency guard against Cargo output without changing a workspace."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class ServerDeps(unittest.TestCase):
    def run_tree(self, dep):
        with tempfile.TemporaryDirectory() as tmp:
            cargo = Path(tmp)/"cargo"
            cargo.write_text("""#!/bin/bash
set -eu
[[ $1 == tree ]] || exit 2
while [[ $1 != -p ]]; do shift; done
echo "$2 v0.1.0"
if [[ $2 == privchat-msg ]]; then
    if [[ $DEP == unavailable ]]; then exit 7; fi
    echo "$DEP v1.2.3 (*)"
fi
""")
            cargo.chmod(0o700)
            return subprocess.run(["bash", Path(__file__).with_name("check-server-deps.sh")],
                                  env=dict(os.environ, PATH=tmp+":"+os.environ["PATH"], DEP=dep),
                                  text=True, capture_output=True)

    def test_rejected(self):
        for dep in ("sled", "sqlx-sqlite", "libsqlite3-sys", "protoc-bin-vendored", "protoc-rust"):
            with self.subTest(dep=dep):
                result = self.run_tree(dep)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("privchat-msg: unexpected server dependency "+dep, result.stderr)

    def test_allowed(self):
        for dep in ("prost", "protobuf", "privchat-protocol", "sqlx-postgres"):
            self.assertEqual(self.run_tree(dep).returncode, 0)

    def test_tree_failure(self):
        self.assertEqual(self.run_tree("unavailable").returncode, 7)
