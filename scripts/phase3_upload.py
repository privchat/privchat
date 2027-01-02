"""Exercise private File owners and the Logic publication pool across Msg loss."""
import base64
import secrets
import signal
import sys
from pathlib import Path
import json
import time
import re
import subprocess


def issuer_failure(path):
    # HTTP errors and panics can include bearer URLs. Return fixed categories
    # and source line numbers only, including when the child failed to flush.
    try:
        with path.open("rb") as log:
            log.seek(max(0, log.seek(0, 2) - 65536))
            tail = log.read(65536)
    except OSError:
        return "missing_log"
    stage = re.search(rb"(owner|shared|claimant) download failed stage=(authorization|key|denied|missing|signing|unknown)(?=\s|$)", tail)
    if stage:
        role = {b"owner":"owner", b"shared":"shared", b"claimant":"claim"}[stage[1]]
        return role + "_download_" + stage[2].decode("ascii")
    for marker, name in (
        (b"private upload callback failed", "callback"),
        (b"owner download failed", "owner_download"),
        (b"shared download failed", "shared_download"),
        (b"remote dedup lookup failed", "dedup"),
        (b"claimant download failed", "claim_download"),
        (b"claim callback failed", "claim_callback"),
        (b"operation timed out", "timeout"),
        (b"Connection refused", "connect"),
    ):
        if marker in tail:
            return name
    location = re.search(rb"coordinator[.]rs:([0-9]{1,5}):", tail)
    if location:
        return "coordinator_line_" + location[1].decode("ascii")
    status = re.search(rb"HTTP status [a-z ]+ [(]([45][0-9]{2}) ", tail)
    if status:
        return "http_" + status[1].decode("ascii")
    return "assertion" if b"Condition failed" in tail else "unknown"


def verify_issuer_queries(lines):
    # Two APIs, each probed before and after publication. Only count completed
    # SDK windows on the independent Logic writer, never the local Msg pool.
    query = ("SELECT CASE WHEN NOT $2 AND EXISTS(SELECT 1 FROM public.privchat_attachment_objects "
             "WHERE plaintext_sha256=$1) THEN 0::bigint ELSE nextval('public.privchat_file_uploads_id_seq') END")
    count = 0
    for line in lines:
        if ("SELECT EXISTS(SELECT 1 FROM public.privchat_attachment_objects WHERE plaintext_sha256=$1)" in line
                or "SELECT nextval('public.privchat_file_uploads_id_seq')" in line):
            raise RuntimeError("unexpected standalone lookup or allocation during SDK preflight")
        if query in line:
            if not line.startswith("logic-publication "):
                raise RuntimeError("upload reservation executed outside Logic")
            count += 1
    if count != 4:
        raise RuntimeError(f"expected four Logic upload decisions, observed {count}")


def sdk_upload(tmp, binary, env, file_ports, sql, attempt_offset=0):
    ports = [file_ports[name] for name in ("file-1", "file-2")]
    result = subprocess.run([binary], cwd=tmp, timeout=120, text=True, errors="replace",
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            env=dict(env, TMPDIR=str(tmp), PRIVCHAT_TEST_FILE_PORTS=json.dumps(ports)))
    # Do not persist SDK logs or HTTP errors containing upload credentials.
    ids = re.findall(r"^PASS chunked upload resume metadata and dedup file_id=([1-9][0-9]{0,18})$",
                     result.stdout, re.MULTILINE)
    whole = "PASS whole upload preflight miss and hit"
    if result.returncode or len(ids) != 1 or result.stdout.splitlines().count(whole) != 1:
        stages = re.findall(r"^([1-6])\)", result.stdout, re.MULTILINE)
        raise RuntimeError(f"SDK File upload failed at stage {stages[-1:]}, exit={result.returncode}")
    rows = sql(f"""
        SELECT count(*), count(*) FILTER (WHERE g.file_id={int(ids[0])}
            AND g.node='file-1' AND g.sealed IS NOT NULL
            AND u.callback_sha256=g.callback_sha256 AND u.original_filename='chunked-probe.bin'
            AND u.claim_key_hash IS NULL AND u.uploader_id>0),
            count(*) FILTER (WHERE g.node='file-1' AND g.sealed IS NULL AND u.file_id IS NULL
                AND right(encode(g.identity,'hex'),2)='57')
        FROM privchat_file_publication_grants g LEFT JOIN privchat_file_uploads u USING(file_id)
        WHERE g.cluster='fixture'""")
    if rows != "6|1|1" or sql("SELECT last_value FROM fixture_grant_attempt") != str(7 + attempt_offset):
        raise RuntimeError("SDK grant mismatch for whole preflight or sealed chunked upload")
    print(whole, flush=True)
    print("PASS SDK chunked upload resume metadata and dedup through Msg", flush=True)


class UploadProbe:
    attempt_offset = 0

    def __init__(self, tmp, binary, ports, clients, start, sql, database, defer=False):
        if list(ports) != ["file-1", "file-2"]:
            raise ValueError("File ports must match storage sources 16 and 17")
        self.tmp, self.sql = tmp, sql
        self.workers = []
        self.launchers = {}
        peers = {p["node"]: p for p in json.loads((tmp/"logic.json").read_text())["peers"]}
        issuers = ["issuer"]
        if "msg-issuer" in peers:
            issuers.append("msg-issuer")
        key = tmp/"site.key"
        key.write_bytes(base64.urlsafe_b64encode(bytes([0x5a])*32).rstrip(b"="))
        key.chmod(0o600)
        bases = {16:"https://one.invalid/files", 17:"https://two.invalid/files"}
        files = []
        for i, (node, port) in enumerate(ports.items(), 1):
            volume = tmp/f"volume-{i}"
            staging = volume/"tmp/uploads"
            staging.mkdir(parents=True)
            control = dict(bind=peers[node]["address"], certificate=str(tmp/(node+".pem")),
                           key=str(tmp/(node+".key")), ca=str(tmp/"directory-ca.pem"),
                           logic_fingerprints=[peers[name]["fingerprint"] for name in issuers])
            signing = tmp/f"{node}-download.key"
            signing.touch(mode=0o600)
            signing.write_bytes(base64.urlsafe_b64encode(secrets.token_bytes(32)).rstrip(b"="))
            completion = dict(source=15+i, storage_root=str(volume), base_urls=bases,
                              keys={1:str(key)}, download_key=str(signing))
            config = tmp/(node+"-listener.json")
            config.write_text(json.dumps(dict(bind=f"127.0.0.1:{port}", session_root=str(staging),
                                              max_inflight=4, control=control, completion=completion,
                                              publication_lookup=True)))
            def launch(suffix="", node=node, config=config):
                return start(node+suffix+".log", [binary/"privchat-file", "--proxy",
                                                  "--config-file", config], clients[node])
            self.launchers[node] = launch
            self.workers.append(launch())
            files.append(dict(node=node, server_name="localhost", storage_source_id=15+i,
                              upload_url=bases[15+i].replace("/files", "/api/app/files")))
        for name in issuers:
            path = tmp/(name+".json")
            settings = dict(directory=json.loads(path.read_text()), files=files,
                            independent_completion=True, remote_grants=True, remote_read_sources=[16,17])
            path.write_text(json.dumps(settings))
        if "msg-issuer" in peers:
            with (tmp/"config.toml").open("a") as config:
                for source, base in bases.items():
                    config.write(f'\n[[file.storage_sources]]\nid = {source}\nstorage_type = "file_node"\nbase_url = "{base}"\n')
            for node, settings in clients.items():
                if peers[node]["role"] == "msg":
                    settings["PRIVCHAT_ATTACHMENT_KEYS"] = "1:" + key.read_text()
                    settings["PRIVCHAT_FILE_OPENER"] = str(tmp/"msg-issuer.json")
        (tmp/"file-ports.json").write_text(json.dumps(list(ports.values())))
        self.tls = start("file-tls.log", [sys.executable, str(Path(__file__).resolve().with_name("phase3_file_tls.py"))], {})
        deadline = time.monotonic() + 15
        while not (tmp/"tls-ports.json").is_file():
            if self.tls.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("File TLS origins failed to initialize")
            time.sleep(.025)
        sql("""
            CREATE SEQUENCE fixture_grant_attempt;
            CREATE FUNCTION fixture_reject_first_grant() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF current_setting('application_name') <> 'logic-publication' THEN
                    RAISE EXCEPTION 'unexpected grant writer';
                END IF;
                IF nextval('fixture_grant_attempt')=1 THEN
                    RAISE EXCEPTION 'reject first publication grant';
                END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER reject_first_grant BEFORE INSERT ON privchat_file_publication_grants
            FOR EACH ROW EXECUTE FUNCTION fixture_reject_first_grant();
            CREATE FUNCTION fixture_publication_writer() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF current_setting('application_name') <> 'logic-publication' THEN
                    RAISE EXCEPTION 'unexpected publication writer';
                END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER check_claim BEFORE INSERT ON privchat_file_uploads
            FOR EACH ROW WHEN (NEW.claim_key_hash IS NOT NULL) EXECUTE FUNCTION fixture_publication_writer();
            CREATE TRIGGER check_publication BEFORE UPDATE OF sealed ON privchat_file_publication_grants
            FOR EACH ROW EXECUTE FUNCTION fixture_publication_writer()""")
        self.launch = lambda: start("file-issuer.log", [binary/"examples/file_listener_test",
                            "--ignored", "--exact", "coordinator::publish_across_coordinator_loss"],
                            {"PRIVCHAT_TEST_DATABASE_URL":database})
        if not defer:
            self.issue()

    def issue(self):
        self.issuer = self.launch()

    def ready(self):
        if self.tls.poll() is not None or any(p.poll() is not None for p in self.workers):
            raise RuntimeError("File exited during coordinator recovery")
        return self.sql("""
            SELECT count(DISTINCT node) FROM privchat_service_slots
             WHERE cluster='fixture' AND role=3 AND node IN ('file-1','file-2')
               AND ready=6 AND NOT draining AND NOT retired
               AND expires_at>statement_timestamp()""") == "2"

    def generation(self, node):
        if node not in ("file-1", "file-2"):
            raise ValueError("unknown File owner")
        return int(self.sql(f"""
            SELECT COALESCE(max(generation),0) FROM privchat_service_slots
            WHERE cluster='fixture' AND role=3 AND node='{node}' AND ready=6
              AND NOT draining AND NOT retired AND expires_at>clock_timestamp()"""))

    def interrupt(self, node):
        from gate_msg_acceptance import until
        old = self.generation(node)
        if not old or not self.ready():
            raise RuntimeError("File pair unavailable before fault")
        worker = self.workers[int(node[-1])-1]
        worker.kill()
        if worker.wait(timeout=10) != -signal.SIGKILL:
            raise RuntimeError("File fault did not kill the expected process")
        until(lambda: self.generation(node) == 0, 45)
        self.require_survivor(node)
        return old

    def require_survivor(self, node):
        other = "file-2" if node == "file-1" else "file-1"
        if (self.generation(node) or not self.generation(other)
                or self.workers[int(other[-1])-1].poll() is not None):
            raise RuntimeError("expected a single surviving File owner")

    def restore(self, node, old):
        from gate_msg_acceptance import until
        self.require_survivor(node)
        replacement = self.launchers[node]("-replacement")
        self.workers[int(node[-1])-1] = replacement

        def registered():
            if replacement.poll() is not None:
                raise RuntimeError("replacement File exited")
            return self.generation(node) > old and self.ready()

        until(registered, 45)

    def advance(self, part):
        if not self.ready():
            raise RuntimeError("File lease lost")
        (self.tmp/f"upload-go-{part}").touch()
        deadline = time.monotonic() + (30 if part == 0 else 15)
        while not (self.tmp/f"upload-done-{part}").exists():
            if self.issuer.poll() is not None or time.monotonic() > deadline:
                reason = issuer_failure(self.tmp/"file-issuer.log")
                raise RuntimeError(f"upload checkpoint {part} failed (issuer exit {self.issuer.poll()}, {reason})")
            time.sleep(.025)
        if part == 2 and self.issuer.wait(timeout=5) != 0:
            raise RuntimeError("upload issuer failed")
        rows = self.sql("""
            SELECT count(*),count(DISTINCT g.node),count(g.sealed),
                   count(u.file_id) FILTER (WHERE u.callback_sha256=g.callback_sha256)
            FROM privchat_file_publication_grants g LEFT JOIN privchat_file_uploads u USING(file_id)
            WHERE g.cluster='fixture'""")
        if self.sql("SELECT last_value FROM fixture_grant_attempt") != str((3,4,5)[part] + self.attempt_offset):
            raise RuntimeError("missing rejected grant or unexpected issuance retry")
        if rows != ("2|2|0|0", "3|2|1|1", "4|2|4|4")[part] or not self.ready():
            raise RuntimeError("incorrect publication checkpoint")
        claims = self.sql("""
            SELECT count(*), count(DISTINCT c.object_id), count(DISTINCT c.uploader_id),
                   count(*) FILTER (WHERE c.original_filename='claimant.bin'
                     AND c.file_id<>u.file_id AND c.uploader_id=u.uploader_id+100)
            FROM privchat_file_uploads c
            LEFT JOIN privchat_file_uploads u ON u.object_id=c.object_id AND u.claim_key_hash IS NULL
            WHERE c.claim_key_hash IS NOT NULL""")
        expected = (0,1,3)[part]
        if claims != "|".join([str(expected)]*4):
            raise RuntimeError("incorrect claim count or identity")
        if part == 2:
            downloads = self.tmp/"signed-downloads"
            if not downloads.is_file() or downloads.read_text() != "3":
                raise RuntimeError("missing signed File downloads")
            print("PASS signed HTTPS File downloads and byte ranges on three objects", flush=True)
        if part == 2:
            print("PASS private whole upload mode isolation, verification and replay", flush=True)
        print("remote File owners 2 bytes each", (part+1)*65536, "published", expected,
              "claimed", expected, flush=True)


def upload_handoff(backend, switch, upload):
    """Hold the SDK's first status request across coordinator loss on loopback."""
    import hashlib
    import http.client
    import http.server
    import threading

    class Probe(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def relay(self):
            self.connection.settimeout(10)
            size = int(self.headers.get("Content-Length", "0"))
            token = self.headers["X-Upload-Token"]
            if not token or not 0 <= size <= 16 * 1024 * 1024:
                raise ValueError("invalid upload request")
            digest = hashlib.sha256(token.encode()).digest()
            state = self.server
            if state.digest is None:
                state.digest = digest
            if state.digest != digest or state.completed:
                raise ValueError("unexpected upload session")
            if self.command == "PUT":
                if not size or self.path != f"/api/app/files/chunk?offset={state.offset}":
                    raise ValueError("non-contiguous chunk")
            elif self.command == "GET":
                if self.path != "/api/app/files/status" or not state.offset or state.cut:
                    raise ValueError("invalid handoff point")
                state.cut = state.offset
                try:
                    switch()
                except Exception as error:
                    # Propagate only the exception type across the HTTP thread.
                    state.switch_failure = type(error).__name__
                    raise
            elif self.path != "/api/app/files/complete" or not 0 < state.cut < state.offset:
                raise ValueError("missing post-handoff chunk")
            body = self.rfile.read(size)
            if len(body) != size:
                raise ValueError("short upload")
            headers = {k: self.headers[k] for k in ("X-Upload-Token", "X-Chunk-SHA256", "Content-Type")
                       if k in self.headers}
            upstream = http.client.HTTPConnection("127.0.0.1", backend, timeout=15)
            try:
                upstream.request(self.command, self.path, body, headers)
                response = upstream.getresponse()
                data = response.read()
                if response.status != 200:
                    raise ValueError("File rejected request")
            finally:
                upstream.close()
            if self.command == "PUT":
                state.offset += size
            state.completed = self.command == "POST"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        do_GET = do_PUT = do_POST = relay

    class Listener(http.server.HTTPServer):
        digest = None
        offset = cut = 0
        completed = failed = False
        switch_failure = None

        def handle_error(self, request, client_address):
            self.failed = True  # Never log headers, token or response body.

    with Listener(("127.0.0.1", 0), Probe) as server:
        thread = threading.Thread(target=server.serve_forever, args=(.05,))
        thread.start()
        try:
            try:
                upload(server.server_port)
            finally:
                server.shutdown()
                thread.join()
        except Exception:
            if server.switch_failure:
                raise RuntimeError(f"coordinator handoff failed ({server.switch_failure})") from None
            raise
        if server.failed or not server.completed:
            raise RuntimeError("missing contiguous File transfer across coordinator change")
        print("PASS SDK upload token and offset survived coordinator change", flush=True)
