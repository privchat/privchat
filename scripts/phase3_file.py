"""Run the frozen File/Logic integration harness on private PostgreSQL sockets."""
from pathlib import Path
import os
import re
import signal
import subprocess
import sys
import tempfile
from urllib.parse import quote

from pg_fixture_slots import startup


CASES = {
    "file_resumes_embedded_session_without_database_credentials",
    "logic_opens_a_proxy_upload_on_registered_file",
    "placement_avoids_dead_workers_and_preserves_existing_uploads",
    "independent_file_completes_with_private_staging",
    "two_private_volumes_keep_the_winning_object_source",
}


def verify(lines, profile):
    if lines[:1] != [f"isolated {profile} File release"]:
        raise ValueError("wrong File build")
    cases = [line for line in lines if line.startswith("test file_listener::")]
    summaries = [line for line in lines if line.startswith("test result:")]
    if (sorted(cases) != sorted(f"test file_listener::{name} ... ok" for name in CASES)
            or len(summaries) != 1 or not re.fullmatch(
                r"test result: ok\. 5 passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out; finished in [0-9.]+s",
                summaries[0])):
        raise ValueError("missing or failed File cases")
    return sorted(CASES)


DOWNLOAD_CASES = {
    "attachment_get_url_authz_rc_gate",
    "attachment_file_and_thumbnail_bind_to_message",
    "authorization_reads_membership_from_the_database_not_the_cache",
    "a_revoked_reference_stops_authorizing_but_a_sibling_reference_still_does",
}


def verify_download(lines, profile):
    cases = [line for line in lines if line.startswith("test ") and not line.startswith("test result:")]
    summaries = [line for line in lines if line.startswith("test result:")]
    if (lines[:1] != [f"isolated {profile} Download release"]
            or sorted(cases) != sorted(f"test {name} ... ok" for name in DOWNLOAD_CASES)
            or len(summaries) != 1 or not re.fullmatch(
                r"test result: ok\. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in [0-9.]+s",
                summaries[0])):
        raise ValueError("incomplete attachment authorization checks")
    return sorted(DOWNLOAD_CASES)


DIRECTORY_CASE = "remote_moderation_checks_claim_role_and_lease"
DIRECTORY_CASES = (DIRECTORY_CASE, "remote_standalone_receipts", "renewal_busy_reuses_session_then_fails_over")


def verify_directory(lines, profile):
    headers = [line for line in lines if line.startswith("isolated ")]
    results = [line for line in lines if line.startswith("test ")]
    if (headers != [f"isolated {profile} Directory release"]
            or results[:-1] != [f"test {case} ... ok" for case in DIRECTORY_CASES]
            or not re.fullmatch(
                r"test result: ok\. 3 passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out; finished in [0-9.]+s",
                results[-1])):
        raise ValueError("missing or invalid Logic snapshot, standalone receipt or renewal failover evidence")
    return DIRECTORY_CASE


def main(profile, download=False, directory=False):
    if not re.fullmatch(r"phase3-\d{14}", profile):
        raise ValueError("invalid profile")
    release = (Path("target") / profile / "release").resolve(strict=True)
    title = "Directory" if directory else "Download" if download else "File"
    header = f"isolated {profile} {title} release"
    print(header, flush=True)
    with tempfile.TemporaryDirectory(prefix="pc-file-", dir="/tmp") as tmp:
        env = {k:v for k,v in os.environ.items()
               if not k.startswith(("PG", "PRIVCHAT_", "DATABASE_URL", "RUST_TEST"))}
        env.update(PGHOST=tmp, PGPORT="5432", PGUSER="fixture")

        def run(*args, timeout=60, **kwargs):
            return subprocess.run(args, env=env, cwd=tmp, check=True, timeout=timeout, **kwargs)

        run("initdb", "-D", "pg", "-U", "fixture", "-A", "trust",
            "--locale=C", "-E", "UTF8", stdout=subprocess.DEVNULL)
        try:
            with startup(False):
                run("pg_ctl", "-D", "pg", "-o", f"-h '' -k {tmp}", "-l", "pg.log", "-w", "start")
            url = "postgres://fixture@" + quote(tmp, safe="") + "/"
            databases = ("directory_test", "standalone_directory_test") if directory else ("files_test",) if download else ("files_test", "directory_test")
            for db in databases:
                run("createdb", db)
                env["DATABASE_URL"] = url + db
                run(release / "privchat-logic", "migrate")
            del env["DATABASE_URL"]
            env.update(PRIVCHAT_TEST_DATABASE_URL=url+"files_test",
                       PRIVCHAT_TEST_DIRECTORY_URL=url+"directory_test",
                       PRIVCHAT_TEST_BIN_DIR=str(release))
            if download:
                output = run(release / "examples/attachment_authz_db_test", "--test-threads=1", "--color=never",
                             stdout=subprocess.PIPE, text=True).stdout
                print(output, flush=True)
                verify_download([header, *output.splitlines()], profile)
                return
            if directory:
                # Each suite creates the same fixed users, channels and account names.
                env["PRIVCHAT_TEST_STANDALONE_DIRECTORY_URL"] = url + "standalone_directory_test"
                from directory_fixture import CHANNEL_WRITER_GRANTS, CALL_SWEEP_GRANTS, CALL_INVITE_GRANTS, CALL_MUTATION_GRANTS, CALL_PEER_GRANTS, RTC_WRITER_GRANTS, CALL_EFFECT_GRANTS
                run("psql", "-Xq", "-v", "ON_ERROR_STOP=1", "-d", "directory_test",
                    input="CREATE ROLE channel_writer LOGIN;\n" + CHANNEL_WRITER_GRANTS
                          + "CREATE ROLE call_sweeper LOGIN;\n" + CALL_SWEEP_GRANTS
                          + "CREATE ROLE call_inviter LOGIN;\n" + CALL_INVITE_GRANTS
                          + "CREATE ROLE call_mutator LOGIN;\n" + CALL_MUTATION_GRANTS
                          + "CREATE ROLE call_signaller LOGIN;\n" + CALL_PEER_GRANTS
                          + "CREATE ROLE rtc_writer LOGIN;\n" + RTC_WRITER_GRANTS
                          + "CREATE ROLE call_effect_writer LOGIN;\n" + CALL_EFFECT_GRANTS, text=True)
                env["PRIVCHAT_TEST_CALL_EFFECT_URL"] = (
                    "postgres://call_effect_writer@" + quote(tmp, safe="") + "/directory_test")
                env["PRIVCHAT_TEST_RTC_URL"] = (
                    "postgres://rtc_writer@" + quote(tmp, safe="") + "/directory_test")
                env["PRIVCHAT_TEST_CALL_PEER_URL"] = (
                    "postgres://call_signaller@" + quote(tmp, safe="") + "/directory_test")
                env["PRIVCHAT_TEST_CALL_MUTATION_URL"] = (
                    "postgres://call_mutator@" + quote(tmp, safe="") + "/directory_test")
                env["PRIVCHAT_TEST_CALL_INVITE_URL"] = (
                    "postgres://call_inviter@" + quote(tmp, safe="") + "/directory_test")
                env["PRIVCHAT_TEST_CALL_SWEEP_URL"] = (
                    "postgres://call_sweeper@" + quote(tmp, safe="") + "/directory_test")
                env["PRIVCHAT_TEST_CHANNEL_WRITER_URL"] = (
                    "postgres://channel_writer@" + quote(tmp, safe="") + "/directory_test")
                cmd = [release / "examples/directory", "--exact", *DIRECTORY_CASES]
            else:
                # TLS MinIO has its own isolated fixture in test-independent-s3.sh.
                cmd = [release / "examples/file_listener_test", "--exact",
                       *(f"file_listener::{name}" for name in sorted(CASES))]
            cmd.extend(["--ignored", "--test-threads=1", "--color=never"])
            # A killed Rust harness cannot run its child-process Drop guards.
            with subprocess.Popen(cmd, env=env, cwd=tmp, start_new_session=True,
                                  stdout=subprocess.PIPE, text=True) as proc:
                try:
                    output, _ = proc.communicate(timeout=240)
                    print(output, flush=True)
                    if proc.returncode:
                        raise subprocess.CalledProcessError(proc.returncode, cmd)
                finally:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
            check = verify_directory if directory else verify
            check([header, *output.splitlines()], profile)
        finally:
            if (Path(tmp) / "pg/postmaster.pid").exists():
                run("pg_ctl", "-D", "pg", "-m", "fast", "-w", "stop")


if __name__ == "__main__":
    if len(sys.argv) < 2 or sys.argv[2:] not in ([], ["--download"], ["--directory"]):
        raise SystemExit("expected profile [--download|--directory]")
    main(sys.argv[1], download=sys.argv[2:] == ["--download"], directory=sys.argv[2:] == ["--directory"])
