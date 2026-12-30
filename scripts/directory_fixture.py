"""Short-lived mTLS identities for the local Raft migration test."""
import hashlib
import json
import re
import ssl
import subprocess


def configure(tmp, bind, voters, gates, projection=None):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=tmp, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

    ca = tmp / "directory-ca.pem"
    openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=fixture", "-keyout", "ca.key", "-out", ca)
    (tmp / "leaf.ext").write_text("subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n")
    peers, clients = [], {}
    identities = [("logic", "server", bind)]
    identities.extend(("msg", str(i), addr) for i, addr in enumerate(voters, 1))
    identities.extend(("gate", node, addr) for node, addr in gates.items())
    for serial, (role, node, addr) in enumerate(identities, 1):
        key, cert = tmp / (node + ".key"), tmp / (node + ".pem")
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=" + node,
                "-keyout", key, "-out", "leaf.csr")
        key.chmod(0o600)
        openssl("x509", "-req", "-in", "leaf.csr", "-CA", ca, "-CAkey", "ca.key",
                "-set_serial", str(serial), "-days", "1", "-extfile", "leaf.ext", "-out", cert)
        settings = dict(cluster="fixture", ca=str(ca), certificate=str(cert), key=str(key))
        if role == "logic":
            server = dict(settings, bind=bind, peers=peers, max_inflight=32)
            continue
        der = ssl.PEM_cert_to_DER_cert(cert.read_text())
        peers.append(dict(role=role, node=node, address=addr, capabilities=1,
                          fingerprint=hashlib.sha256(der).hexdigest()))
        file = tmp / (node + ".json")
        file.write_text(json.dumps(dict(settings, node=node, seeds=[bind], server_name="localhost")))
        clients[node] = {"PRIVCHAT_DIRECTORY_CLIENT": str(file)}
    if projection:
        server["projection_bind"] = projection
        for i in range(1, len(voters) + 1):
            clients[str(i)]["PRIVCHAT_REMOTE_MODERATION"] = "plan"
            clients[str(i)]["PRIVCHAT_PROJECTION_SEEDS"] = json.dumps([projection])
    (tmp / "logic.json").write_text(json.dumps(server))
    return clients


class ProjectionAudit:
    """Reject local fallback and capture the writer of the lost-ACK message."""

    def __init__(self, sql, logic, groups):
        self.sql = sql
        self.logic = logic
        self.groups = groups
        self.owners = []

    def elected(self, node):
        assert self.logic.poll() is None
        rows = self.sql("""
            SELECT c.slot,c.term,p.node,p.boot
            FROM privchat_raft_cursor c JOIN privchat_raft_projector p USING(slot,term)
            WHERE p.cluster='fixture' AND (c.slot<>1 OR p.recovered_term=c.term)
            ORDER BY c.slot""").splitlines()
        slots = [row.split("|") for row in rows]
        assert len(slots) == self.groups
        assert all(int(slot) == i and int(term) > 0 and int(name) == node
                   for i, (slot, term, name, _) in enumerate(slots, 1))
        assert len({s[3] for s in slots}) == 1
        self.owners.append((node, [int(s[1]) for s in slots], slots[0][3]))
        if len(self.owners) == 1:
            # Session tag is set only on Logic's separate projection pool.
            # Capture the binding inside the transaction that inserts the row.
            self.sql("""
                CREATE FUNCTION require_logic_repair() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF current_setting('application_name') <> 'logic-projector' THEN
                        RAISE EXCEPTION 'unexpected embedded repair';
                    END IF;
                    RETURN NEW;
                END $$;
                CREATE TRIGGER require_logic_delivery BEFORE INSERT ON privchat_message_delivery_receipts
                FOR EACH ROW EXECUTE FUNCTION require_logic_repair();
                CREATE TRIGGER require_logic_cursor_fence BEFORE UPDATE OF term ON privchat_raft_cursor
                FOR EACH ROW EXECUTE FUNCTION require_logic_repair();
                CREATE TRIGGER require_logic_binding BEFORE UPDATE OF term ON privchat_raft_projector
                FOR EACH ROW EXECUTE FUNCTION require_logic_repair();
                CREATE TRIGGER require_logic_repair BEFORE UPDATE OF recovered_term ON privchat_raft_projector
                FOR EACH ROW EXECUTE FUNCTION require_logic_repair();
                CREATE TABLE fixture_projection_evidence(
                    id bigint PRIMARY KEY, node int, term bigint, boot uuid);
                CREATE FUNCTION require_logic_projection() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF current_setting('application_name') <> 'logic-projector' THEN
                        RAISE EXCEPTION 'unexpected embedded commit';
                    END IF;
                    IF NEW.content->>'content' LIKE 'restart-ack-%' THEN
                        INSERT INTO fixture_projection_evidence
                        SELECT NEW.id,node::int,term,boot FROM privchat_raft_projector WHERE slot=1;
                    END IF;
                    RETURN NEW;
                END $$;
                CREATE TRIGGER require_logic_projection BEFORE INSERT ON privchat_commit_log
                FOR EACH ROW EXECUTE FUNCTION require_logic_projection()""")

    def verify(self, scenario):
        assert self.logic.poll() is None
        if scenario == "burst":
            assert len(self.owners) == 1
            # The trigger above rejects every insert from another connection pool.
            count = self.sql("SELECT count(*) FROM privchat_commit_log WHERE content->>'content' LIKE 'gate-load-%'")
            assert count == "400"
            # A stalled peer may not ACK every message. All first ACKs observed
            # for this workload must belong to a direct pair and the right sender.
            receipts = self.sql("""
                SELECT count(*), count(DISTINCT r.server_message_id),
                       count(*) FILTER (WHERE r.sender_id=m.sender_id AND r.channel_id=m.channel_id
                         AND r.recipient_user_id<>m.sender_id AND c.channel_type=0
                         AND ((c.direct_user1_id=m.sender_id AND c.direct_user2_id=r.recipient_user_id)
                           OR (c.direct_user2_id=m.sender_id AND c.direct_user1_id=r.recipient_user_id))
                         AND r.delivered_at>0 AND r.created_at=r.delivered_at)
                FROM privchat_message_delivery_receipts r
                JOIN privchat_commit_log l ON l.server_msg_id=r.server_message_id
                LEFT JOIN privchat_messages m ON m.message_id=l.server_msg_id AND m.channel_id=l.channel_id
                LEFT JOIN privchat_channels c ON c.channel_id=m.channel_id
                WHERE l.content->>'content' LIKE 'gate-load-%' AND r.receipt_type='delivered'""")
            total, unique, valid = map(int, receipts.split("|"))
            assert 0 < total == unique == valid <= 400, "invalid first delivery acknowledgments"
            print("remote first delivery receipts", total, flush=True)
            print("remote projection verified durable burst", count, flush=True)
            return
        assert scenario == "crash"
        first, second = self.owners
        assert first[0] != second[0] and first[2] != second[2]
        assert all(a < b for a, b in zip(first[1], second[1]))
        evidence = self.sql("""
            SELECT e.node,e.term,e.boot FROM fixture_projection_evidence e
            JOIN privchat_commit_log c USING(id)
            WHERE c.content->>'content' LIKE 'restart-ack-%'""")
        assert evidence == f"{second[0]}|{second[1][0]}|{second[2]}"
        print("remote projection verified", json.dumps([first[:2], second[:2]]), flush=True)


def verify_receipt_session(log, offset):
    # Only the dedicated planner session logs prepared statements. Never
    # copy the fixture's PostgreSQL log or any parameter values to reports.
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    statement = (rb"(?m)^logic-planner LOG:\s+execute [^:\n]+: SELECT session_state=0 AND session_version=\$3"
                 rb"\s+FROM privchat_devices WHERE user_id=\$1 AND device_id=\$2 FOR SHARE\s*$")
    if not re.search(statement, data):
        raise ValueError("missing remote receipt session check after handoff")


def verify_projection_log(lines):
    """Cross-check elected nodes, both writer terms and the SDK recovery budget."""
    marker = "remote projection verified "
    recovery = "lost ACK, SIGKILL, recovered same ID, one commit, read reconciled "
    rows = [json.loads(line[len(marker):]) for line in lines if line.startswith(marker)]
    times = [float(line[len(recovery):]) for line in lines if line.startswith(recovery)]
    leaders = [int(line.split()[-1]) for line in lines if line.startswith("Raft leader ")]
    if (len(rows) != 1 or not isinstance(rows[0], list) or len(rows[0]) != 2
            or len(times) != 1 or not 0 < times[0] < 60
            or len(leaders) != 2 or len(set(leaders)) != 2 or not set(leaders) <= {1, 2, 3}):
        raise ValueError("incomplete projection handoff")
    # Reject spliced logs even if each individual marker is present.
    expected = [f"Raft leader {leaders[0]}", "quorum applied, PostgreSQL projection pending",
                f"Raft leader {leaders[1]}", "replayed unread ", "remote receipt session verified", recovery,
                "two consecutive idle samples on 3 processes",
                "identical applied prefixes across all voters through ", marker]
    order = [i for line in lines for i, value in enumerate(expected) if line.startswith(value)]
    if order != list(range(len(expected))):
        raise ValueError("out-of-order projection evidence")
    if lines.count("remote receipt session verified") != 1:
        raise ValueError("invalid receipt evidence")
    unread = next(line for line in lines if line.startswith("replayed unread "))
    if int(unread.split()[-1]) <= 0:
        raise ValueError("missing replayed unread")
    for leader, row in zip(leaders, rows[0]):
        if (not isinstance(row, list) or len(row) != 2 or type(row[0]) is not int or row[0] != leader
                or not isinstance(row[1], list) or len(row[1]) != 2
                or not all(type(term) is int and term > 0 for term in row[1])):
            raise ValueError("invalid projection owner")
    if not all(a < b for a, b in zip(rows[0][0][1], rows[0][1][1])):
        raise ValueError("stale projection writer")
    return dict(owners=rows[0], recovery_s=times[0], remote_receipt=True)
