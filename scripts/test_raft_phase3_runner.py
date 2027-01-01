"""Check release sequencing and failure handling without compiling or starting services."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class DeploymentProfiles(unittest.TestCase):
    def test_reject_partial_or_mixed_profiles_before_startup(self):
        script = Path(__file__).with_name("gate_msg_e2e.py")
        for flags, error in [
            (["split", "--raft-release"], "single non-Raft Msg"),
            (["split", "--remote-projection"], "single non-Raft Msg"),
            (["regional"], "complete two-group"),
            (["regional", "--raft-release", "--raft-groups", "2", "--acceptance", "crash",
              "--pg-failover", "--pool"], "complete two-group"),
        ]:
            with self.subTest(flags=flags):
                run = subprocess.run([sys.executable, script, *flags], text=True,
                                     capture_output=True, timeout=10)
                self.assertEqual(run.returncode, 2)
                self.assertIn(error, run.stderr)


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
        shutil.copyfile(Path(__file__).with_name("server-targets.sh"), scripts/"server-targets.sh")
        self.profile = "phase3-20261228165802"
        self.out = self.repo/".artifacts"/self.profile
        tools = root/"bin"
        tools.mkdir()
        self.env = dict(os.environ, PATH=str(tools)+":"+os.environ["PATH"])
        self.env.update(TMPDIR=str(root), REAL_PYTHON=sys.executable)
        self.env.pop("PYTHONOPTIMIZE", None)
        for cmd, code in {
            "cargo": """
            command=" $* "
            action=$1
            while [[ $1 != --target-dir ]]; do shift; done
            d=$2/release
            if [[ $action == clean ]]; then
                [[ $2 == "$TMPDIR"/privchat-phase3.*/target && -e "$2/CACHEDIR.TAG" ]]
                if [[ ${FAIL:-} == cleanup ]]; then exit 9; fi
                echo "$2" >>"$TMPDIR/cleaned"
                exec "$REAL_PYTHON" -c 'import shutil,sys;shutil.rmtree(sys.argv[1])' "$2"
            fi
            [[ $action == build ]]
            [[ ! -e $2 || -e $2/CACHEDIR.TAG ]]
            mkdir -p "$d/examples"
            touch "$2/CACHEDIR.TAG"
            touch "$d/intermediate"
            if [[ $PWD == */privchat-sdk ]]; then
                if [[ ${FAIL:-} == sdk-build ]]; then exit 17; fi
                [[ "$command" == *" --example chunked "* ]]
                touch "$d/examples/accounts" "$d/examples/chunked"
            elif [[ "$command" == *" --bin privchat "* ]]; then
                [[ "$command" != *"privchat-logic"* ]]
                touch "$d/privchat"
            elif [[ "$command" == *" --bin privchat-logic "* ]]; then
                [[ "$command" == *" --features privchat-logic/directory-link "* ]]
                touch "$d"/{privchat-msg,privchat-gate,privchat-logic,privchat-file}
            elif [[ "$command" == *" --test resumable_upload_e2e_test "* ]]; then
                mkdir -p "$d/deps"
                [[ "$command" == *" --test attachment_authz_db_test "* ]]
                touch "$d/deps/resumable_upload_e2e_test-fake" "$d/deps/attachment_authz_db_test-fake"
            elif [[ "$command" == *" --test directory "* ]]; then
                [[ "$command" == *" -p privchat-logic "* && "$command" == *" --features directory-link "* ]]
                echo test-only >"$d/privchat-logic"
                echo test-only >"$d/privchat"
                touch "$d/deps/directory-fake"
            elif [[ "$command" == *" --example capacity_ping "* ]]; then
                touch "$d"/examples/{capacity_ping,raft_native_probe}
            else
                exit 19
            fi
            chmod -R +x "$d" """,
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

    def check_cleanup(self):
        paths = (self.repo.parent/"cleaned").read_text().splitlines()
        self.assertEqual(len(set(paths)), 2)
        self.assertEqual(len(paths), 2)
        self.assertTrue(all(not Path(path).parent.exists() for path in paths))

    def test_cleanup_on_partial_build_preserves_other_runs(self):
        other = self.repo/"target"/"prior"/"release"
        other.mkdir(parents=True)
        (other/"privchat").write_text("running")
        self.env["FAIL"] = "sdk-build"
        self.assertEqual(self.invoke("preflight").returncode, 17)
        self.check_cleanup()
        self.assertEqual((other/"privchat").read_text(), "running")
        self.assertFalse((self.out/"acceptance.status").exists())

    def test_directory_harness_cannot_replace_deployment_binaries(self):
        result = self.invoke("build")
        self.assertEqual(result.returncode, 0, result.stderr)
        release = self.repo/"target"/self.profile/"release"
        for name in ("privchat", "privchat-logic"):
            self.assertEqual((release/name).read_bytes(), b"")
        (release/"examples/directory").write_text("edit")
        self.assertNotEqual(self.invoke("verify-inputs").returncode, 0)

    def test_rejects_changed_file_worker(self):
        result = self.invoke("build")
        self.assertEqual(result.returncode, 0, result.stderr)
        worker = self.repo/"target"/self.profile/"release/privchat-file"
        self.assertTrue(worker.is_file())
        worker.write_text("edit")
        self.assertNotEqual(self.invoke("verify-inputs").returncode, 0)

    def test_catalog_is_required_for_standalone_and_routed_crash_only(self):
        self.env["PRIVCHAT_TEST_GATE_CATALOG"] = "0"
        (self.repo/"scripts/gate-msg-e2e.sh").write_text(
            'if [[ "$*" == "split" || "$*" == "regional --raft-release --raft-groups 2 --acceptance crash --pg-failover --pool --routed-ingress" ]]; then echo "$PRIVCHAT_TEST_GATE_CATALOG"; '
            'else [[ "$PRIVCHAT_TEST_GATE_CATALOG" == 0 ]]; fi\n')
        result = self.invoke("preflight")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.out/"standalone.log").read_text(), "1\n")

        self.assertEqual((self.out/"remote-routed.log").read_text(), "1\n")

    def test_success_and_tampered_sdk(self):
        result = self.invoke("preflight")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_cleanup()
        for repo in (self.repo, self.repo.parent/"privchat-sdk"):
            self.assertFalse((repo/"target"/self.profile/"release/intermediate").exists())
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines(),
                         "directory file download standalone frozen timeout native faults recovery archive migrate remote-projection remote-pg remote-routed remote-burst capacity pool smoke routed-smoke passed".split())
        self.assertEqual(self.invoke("verify-inputs").returncode, 0)
        (self.repo.parent/"privchat-sdk/target"/self.profile/"release/examples/accounts").write_text("edit")
        self.assertNotEqual(self.invoke("verify-inputs").returncode, 0)
        self.assertNotEqual(self.invoke("preflight").returncode, 0)

    def test_build_releases_resources_before_one_shot_run(self):
        self.assertEqual(self.invoke("build").returncode, 0)
        self.check_cleanup()
        self.assertFalse((self.out/"acceptance.status").exists())
        result = self.invoke("run-built")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.invoke("run-built").returncode, 1)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines().count("passed"), 1)
        self.check_cleanup()

    def test_reject_source_change_during_pause(self):
        self.assertEqual(self.invoke("build").returncode, 0)
        (self.repo.parent/"msgtrans/source.rs").write_text("changed")
        self.assertNotEqual(self.invoke("run-built").returncode, 0)
        self.assertFalse((self.out/"acceptance.status").exists())

    def test_run_built_requires_success_and_preserves_failures(self):
        self.assertNotEqual(self.invoke("run-built").returncode, 0)
        self.assertEqual(self.invoke("build").returncode, 0)
        self.env["FAIL"] = "exit"
        self.assertEqual(self.invoke("run-built").returncode, 5)
        self.env.pop("FAIL")
        self.assertNotEqual(self.invoke("run-built").returncode, 0)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines()[-1], "faults")

    def test_cleanup_failure_stops_before_preflight(self):
        self.env["FAIL"] = "cleanup"
        self.assertNotEqual(self.invoke("preflight").returncode, 0)
        self.assertFalse((self.out/"acceptance.status").exists())

    def test_no_pass_after_failing_stage(self):
        self.env["FAIL"] = "exit"
        self.assertEqual(self.invoke("preflight").returncode, 5)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines()[-1], "faults")

    def test_no_pass_after_fixture_change(self):
        self.env["FAIL"] = "change"
        self.assertNotEqual(self.invoke("preflight").returncode, 0)
        self.assertEqual((self.out/"acceptance.status").read_text().splitlines()[-1], "faults")
