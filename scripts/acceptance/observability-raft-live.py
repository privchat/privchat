"""Exercise unmodified regional alert durations with loopback-only metric fixtures and webhooks."""
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time


ALERTS = {
    "PrivChatRaftSampleUnavailable": "warning",
    "PrivChatRaftLeaderUnknown": "critical",
    "PrivChatRaftProjectionStalled": "critical",
    "PrivChatRaftProjectionWaitIncomplete": "warning",
    "PrivChatRaftSlowProposals": "warning",
    "PrivChatRaftHeadroomRejections": "warning",
    "PrivChatRaftHotPageBudgetExceeded": "critical",
    "PrivChatRaftWritePressure": "critical",
    "PrivChatCoordinatorMetricsMissing": "critical",
    "PrivChatNoOnlineSessions": "critical",
}


def expose(role, failed):
    if role == "serving":
        return "privchat_connection_online_sessions " + ("0" if failed else "12") + "\n"
    if role == "missing":
        return "" if failed else "privchat_connection_online_sessions 1\n"
    labels = f'cluster="chat",region="local",node="{role}"'
    # Voter 1's stale positive leader observation must not suppress the alert.
    stale = failed and role == "1"
    pressure = int(failed and role == "2")
    timestamp = int(time.time()) - (120 if stale else 0)
    tick = int(time.monotonic())
    values = dict(proposal_completed_total=30*tick, proposal_slow_total=tick*pressure,
                  proposal_regular_completed_total=10*tick, proposal_regular_slow_total=tick*pressure,
                  headroom_rejections_total=tick*pressure,
                  hot_page_retained_bytes=1024+pressure, hot_page_limit_bytes=1024,
                  leader_id=int(not failed or stale), pending_entries=4*pressure,
                  projection_wait_incomplete_total=int(time.monotonic()) * pressure,
                  stall_seconds=40*pressure, wal_index_throttled=pressure)
    return (f'privchat_raft_sample_timestamp_seconds{{{labels}}} {timestamp}\n' +
            "".join(f'privchat_raft_{key}{{{labels},group="0"}} {value}\n'
                    for key, value in values.items()))


def serve(stack, role, handler):
    server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), handler))
    server.role = role
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stack.callback(server.shutdown)
    return f"127.0.0.1:{server.server_port}"


def launch(stack, root, name, *flags):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{sock.getsockname()[1]}"
    log = stack.enter_context((root/name).open("w"))
    binary = os.environ.get(name.upper()+"_BIN", name)
    proc = subprocess.Popen([binary, "--web.listen-address="+address, *flags],
                            cwd=root, stdout=log, stderr=subprocess.STDOUT)

    def stop():
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
    stack.callback(stop)
    return address, proc


def main():
    started = time.monotonic()
    recovered = threading.Event()
    lock = threading.Lock()
    events = {}
    errors = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path != "/metrics" or self.server.role == "receiver":
                return self.send_error(404)
            body = expose(self.server.role, not recovered.is_set()).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            if self.path != "/alert" or self.server.role != "receiver":
                return self.send_error(404)
            try:
                size = int(self.headers["Content-Length"])
                if not 0 < size <= 65536:
                    raise ValueError("unexpected payload length")
                data = json.loads(self.rfile.read(size))
                with lock:
                    for alert in data["alerts"]:
                        labels = alert["labels"]
                        name, state = labels["alertname"], alert["status"]
                        expected_cluster = "idle" if name == "PrivChatCoordinatorMetricsMissing" else "chat"
                        if (data["receiver"] != "local" or labels["severity"] != ALERTS[name]
                                or labels["cluster"] != expected_cluster or labels["region"] != "local"
                                or state not in ("firing", "resolved") or not alert["fingerprint"]):
                            raise ValueError("unexpected regional alert")
                        if name in {"PrivChatRaftSlowProposals", "PrivChatRaftHeadroomRejections",
                                    "PrivChatRaftHotPageBudgetExceeded"} and (
                                labels.get("node"), labels.get("group")) != ("2", "0"):
                            raise ValueError("unexpected alert voter or group")
                        if state == "resolved" and not recovered.is_set():
                            raise ValueError("premature resolution")
                        key = (name, state)
                        if key not in events:
                            events[key] = alert["fingerprint"]
                            print(name, state, round(time.monotonic()-started, 2), flush=True)
                        if events[key] != alert["fingerprint"]:
                            raise ValueError("alert identity changed")
            except (KeyError, ValueError, TypeError) as exc:
                with lock:
                    errors.append(str(exc))
                return self.send_error(400)
            self.send_response(204)
            self.end_headers()

    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        rules = Path(__file__).resolve().parents[2]/"deploy/prometheus/regional-raft.rules.yml"
        receiver = serve(stack, "receiver", Handler)
        (root/"receiver.yml").write_text(json.dumps({
            "route": {"receiver": "local", "group_by": ["alertname", "cluster", "region"],
                      "group_wait": "1s", "group_interval": "2s", "repeat_interval": "15m"},
            "receivers": [{"name": "local", "webhook_configs": [
                {"url": "http://"+receiver+"/alert", "send_resolved": True}]}]}))
        am, manager = launch(stack, root, "alertmanager", "--config.file=receiver.yml",
                             "--storage.path=am", "--cluster.listen-address=")
        voters = [{"targets": [serve(stack, node, Handler)],
                   "labels": dict(cluster="chat", region="local", node=node)} for node in "123"]
        apps = [{"targets": [serve(stack, role, Handler)],
                 "labels": dict(cluster=cluster, region="local", expect_traffic="true")}
                for role, cluster in (("serving", "chat"), ("missing", "idle"))]
        (root/"prom.yml").write_text(json.dumps({
            "global": {"scrape_interval": "15s"}, "rule_files": [str(rules)],
            "alerting": {"alertmanagers": [{"static_configs": [{"targets": [am]}]}]},
            "scrape_configs": [{"job_name": "privchat-raft", "honor_labels": True, "static_configs": voters},
                               {"job_name": "privchat-coordinator", "static_configs": apps}]}))
        _, prom = launch(stack, root, "prometheus", "--config.file=prom.yml", "--storage.tsdb.path=tsdb")
        for state, limit in (("firing", 400), ("resolved", 100)):
            deadline = time.monotonic()+limit
            while True:
                for name, proc in (("alertmanager", manager), ("prometheus", prom)):
                    if proc.poll() is not None:
                        raise RuntimeError((root/name).read_text()[-1200:])
                with lock:
                    if errors:
                        raise ValueError(errors)
                    missing = [name for name in ALERTS if (name, state) not in events]
                    if not missing:
                        break
                if time.monotonic() >= deadline:
                    raise TimeoutError((state, missing))
                time.sleep(1)
            recovered.set()
        if any(events[name, "firing"] != events[name, "resolved"] for name in ALERTS):
            raise ValueError("mismatched resolution")
        print("PASS regional alert delivery and recovery", len(ALERTS))


if __name__ == "__main__":
    main()
