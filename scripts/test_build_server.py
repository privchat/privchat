"""Check Cargo selection and release validation without a compiler."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class BuildServer(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        cargo = self.root / "cargo"
        cargo.write_text("""#!/usr/bin/env bash
set -eu
while (($#)); do
  case "$1" in
    --target-dir) shift; dir="$1/release"; mkdir -p "$dir" ;;
    --bin) shift; touch "$dir/$1"; chmod +x "$dir/$1" ;;
  esac
  shift
done
""")
        cargo.chmod(0o755)

    def build(self, *args):
        env = dict(os.environ, PATH=f"{self.root}:{os.environ['PATH']}",
                   CARGO_TARGET_DIR=str(self.root), CARGO_BUILD_TARGET="")
        return subprocess.run(["bash", Path(__file__).with_name("build-server.sh"), *args],
                              env=env, capture_output=True, text=True)

    def test_modes(self):
        for mode, names in [
            ("monolith", {"privchat"}),
            ("split", {"privchat-gate", "privchat-msg", "privchat-logic", "privchat-file"}),
        ]:
            result = self.build(mode)
            self.assertEqual(result.returncode, 0, result.stderr)
            release = self.root / mode / "release"
            self.assertEqual({p.name for p in release.iterdir()}, names)
            stale = release / ("privchat" if mode == "split" else "privchat-msg")
            stale.touch(mode=0o755)
            self.assertIn("unexpected executable", self.build(mode).stderr)
            self.assertTrue(stale.exists())

    def test_invalid_modes(self):
        for args in [(), ("all",), ("split", "monolith")]:
            self.assertEqual(self.build(*args).returncode, 2)
