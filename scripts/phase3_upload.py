"""Exercise two live File owners across loss of the Msg coordinator."""
import hashlib
from http.client import HTTPConnection
import json
import secrets
import time


class UploadProbe:
    unit = 65536

    def __init__(self, tmp, binary, ports, clients, start, sql):
        self.sql = sql
        self.ports = ports
        self.workers = []
        self.tokens = []
        root = tmp / "shared-staging"
        for i, (node, port) in enumerate(ports.items(), 1):
            # Seed only an existing session. File must recover and update all
            # part state through its normal HTTP interface without PG access.
            uid, secret = secrets.token_hex(16), secrets.token_hex(32)
            self.tokens.append(uid + "." + secret)
            session = root / "chunked" / uid
            (session / "parts").mkdir(parents=True)
            (session / "session.lock").touch()
            (session / "manifest.json").write_text(json.dumps(dict(
                file_node=node, secret_sha256=hashlib.sha256(secret.encode()).hexdigest(),
                uploader_id=i, total_size=3*self.unit, file_type="file", business_type="chat",
                filename="fixture.bin", mime_type="application/octet-stream",
                expires_at=int(time.time())+600, reserved_file_id=i)))
            config = tmp / (node + "-listener.json")
            config.write_text(json.dumps(dict(bind=f"127.0.0.1:{port}",
                                             session_root=str(root), max_inflight=4)))
            self.workers.append(start(node+".log", [binary/"privchat-file", "--resume-only",
                                                     "--config-file", config], clients[node]))

    def ready(self):
        if any(p.poll() is not None for p in self.workers):
            raise RuntimeError("File exited during coordinator recovery")
        return self.sql("""
            SELECT count(DISTINCT node) FROM privchat_service_slots
             WHERE cluster='fixture' AND role=3 AND node IN ('file-1','file-2')
               AND ready=2 AND NOT draining AND NOT retired
               AND expires_at>statement_timestamp()""") == "2"

    def request(self, port, owner, part=None, refused=False):
        headers = {"X-Upload-Token": self.tokens[owner]}
        method, path, body = "GET", "status", None
        if part is not None:
            method, path = "PUT", f"chunk?offset={part*self.unit}"
            body = bytes([1+3*owner+part])*self.unit
            headers["X-Chunk-SHA256"] = hashlib.sha256(body).hexdigest()
        conn = HTTPConnection("127.0.0.1", port, timeout=3)
        try:
            conn.request(method, "/api/app/files/"+path, body, headers)
            response = conn.getresponse()
            data = json.loads(response.read())
            if refused:
                if response.status != 503 or data["code"] != 3:
                    raise RuntimeError("wrong File owner accepted upload")
                return
            if response.status != 200 or data["code"] != 0:
                raise RuntimeError(f"File {method} returned {response.status}")
            return data["data"]
        finally:
            conn.close()

    def advance(self, part):
        if not self.ready():
            raise RuntimeError("File lease lost")
        for owner, port in enumerate(self.ports.values()):
            self.request(port, 1-owner, part, refused=True)
            before = self.request(port, owner)
            if before["received_bytes"] != part*self.unit or before["completed"]:
                raise RuntimeError("unexpected upload prefix")
            for outcome in ("written", "already_present"):
                result = self.request(port, owner, part)
                if (result["outcome"] != outcome or result["complete"] != (part == 2)
                        or result["received_bytes"] != (part+1)*self.unit):
                    raise RuntimeError("incorrect chunk or retry accounting")
            after = self.request(port, owner)
            if (after["received_bytes"] != (part+1)*self.unit or after["completed"]
                    or bool(after["missing"]) != (part < 2)):
                raise RuntimeError("incorrect upload recovery")
        print("remote File owners 2 bytes each", (part+1)*self.unit, flush=True)
