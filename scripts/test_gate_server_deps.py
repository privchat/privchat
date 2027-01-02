"""Check the dependency guard against Cargo output without changing a workspace."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


class ServerDeps(unittest.TestCase):
    def run_tree(self, dep, package="privchat-msg"):
        with tempfile.TemporaryDirectory() as tmp:
            cargo = Path(tmp)/"cargo"
            cargo.write_text("""#!/bin/bash
set -eu
[[ $1 == tree ]] || exit 2
while [[ $1 != -p ]]; do shift; done
if [[ $2 == privchat-internal && " $* " != *" --all-features "* ]]; then exit 9; fi
echo "$2 v0.1.0"
if [[ $2 == privchat-msg && "$PACKAGE" == kernel && " $* " == *" --no-default-features "* ]]; then
    [[ " $* " == *" --edges normal,build,dev "* ]] || exit 9
    echo "$DEP v1.2.3 (*)"
fi
if [[ $2 == "$PACKAGE" ]]; then
    if [[ $DEP == unavailable ]]; then exit 7; fi
    echo "$DEP v1.2.3 (*)"
fi
""")
            cargo.chmod(0o700)
            return subprocess.run(["bash", Path(__file__).with_name("check-server-deps.sh")],
                                  env=dict(os.environ, PATH=tmp+":"+os.environ["PATH"], DEP=dep, PACKAGE=package),
                                  text=True, capture_output=True)

    def test_storage_client_is_file_only(self):
        for package in ("privchat", "privchat-gate", "privchat-msg", "privchat-core",
                        "privchat-internal", "privchat-logic"):
            with self.subTest(package=package):
                self.assertIn("OpenDAL clients belong", self.run_tree("opendal", package).stderr)
        self.assertEqual(self.run_tree("opendal", "privchat-file").returncode, 0)

    def test_embedded_message_storage_boundary(self):
        script = Path(__file__).with_name("check-server-deps.sh").read_text()
        rule = script.split("message_storage_pattern='", 1)[1].split("'", 1)[0]
        for line, expected in (("repo.embedded_pool()?", 0), ("Embedded(Arc<sqlx::PgPool>)", 0),
                               ("Embedded(PgPool)", 0), ("Embedded(Embedded)", 1)):
            with self.subTest(line=line):
                self.assertEqual(subprocess.run(["grep", "-Eq", rule], input=line, text=True).returncode, expected)

    def test_call_transaction_boundary(self):
        script = Path(__file__).with_name("check-server-deps.sh").read_text()
        rule = script.split("call_storage_pattern='", 1)[1].split("'", 1)[0]
        for line in ("pool.begin().await?", "db.begin_with (sql)", "tx: sqlx::Transaction<'_, Postgres>"):
            with self.subTest(line=line):
                self.assertEqual(subprocess.run(["grep", "-Eq", rule], input=line, text=True).returncode, 0)

    def test_rejected(self):
        for dep in ("sled", "sqlx-sqlite", "libsqlite3-sys", "protoc-bin-vendored", "protoc-rust"):
            with self.subTest(dep=dep):
                result = self.run_tree(dep)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("privchat-msg: unexpected server dependency "+dep, result.stderr)

    def test_allowed(self):
        for dep in ("prost", "protobuf", "privchat-protocol"):
            self.assertEqual(self.run_tree(dep).returncode, 0)

    def test_role_boundaries(self):
        for package, dep in (("privchat-file", "sqlx-postgres"), ("privchat-logic", "raft"),
                             ("privchat-gate", "privchat-logic"), ("privchat-gate", "privchat-protocol"),
                             ("privchat-gate", "flatbuffers"), ("privchat-internal", "sqlx"), ("privchat-core", "privchat")):
            with self.subTest(package=package, dep=dep):
                self.assertIn("forbidden role dependency", self.run_tree(dep, package).stderr)
        self.assertEqual(self.run_tree("sqlx-postgres", "privchat-logic").returncode, 0)

    def test_msg_storage_boundary(self):
        for dep in ("sqlx", "sqlx-postgres", "privchat-logic", "privchat-file"):
            with self.subTest(dep=dep):
                self.assertIn("forbidden direct dependency", self.run_tree(dep).stderr)

    def test_msg_kernel_does_not_link_the_embedded_server(self):
        for dep in ("privchat", "privchat-logic", "privchat-gate", "privchat-file", "sqlx", "redis"):
            with self.subTest(dep=dep):
                result = self.run_tree(dep, "kernel")
                self.assertIn("forbidden kernel dependency", result.stderr)
        self.assertEqual(self.run_tree("privchat-internal", "kernel").returncode, 0)

    def test_tree_failure(self):
        self.assertEqual(self.run_tree("unavailable").returncode, 7)
