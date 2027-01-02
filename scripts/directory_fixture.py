"""Short-lived mTLS identities for the local Raft migration test."""
import hashlib
import json
import re
import ssl
import subprocess


def configure(tmp, bind, voters, gates, projection=None, files=None, backup=None, split_clients=False, msg_issuer=False, routed=False):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=tmp, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

    ca = tmp / "directory-ca.pem"
    openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", "/CN=fixture", "-keyout", "ca.key", "-out", ca)
    (tmp / "leaf.ext").write_text("subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n")
    peers, clients = [], {}
    identities = [("logic", "server", bind)]
    if backup:
        identities.append(("logic", "backup", backup[0]))
    identities.extend(("msg", str(i), addr) for i, addr in enumerate(voters, 1))
    identities.extend(("gate", node, addr) for node, addr in gates.items())
    identities.extend(("file", node, addr) for node, addr in (files or {}).items())
    if files:
        identities.append(("logic", "issuer", bind))
        if msg_issuer:
            identities.append(("logic", "msg-issuer", bind))
    for serial, (role, node, addr) in enumerate(identities, 1):
        key, cert = tmp / (node + ".key"), tmp / (node + ".pem")
        openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=" + node,
                "-keyout", key, "-out", "leaf.csr")
        key.chmod(0o600)
        openssl("x509", "-req", "-in", "leaf.csr", "-CA", ca, "-CAkey", "ca.key",
                "-set_serial", str(serial), "-days", "2", "-extfile", "leaf.ext", "-out", cert)
        settings = dict(cluster="fixture", ca=str(ca), certificate=str(cert), key=str(key))
        if role == "logic" and node == "server":
            server = dict(settings, bind=bind, peers=peers, max_inflight=32)
            continue
        if role == "logic" and node == "backup":
            standby = dict(settings, bind=backup[0], projection_bind=backup[1], peers=peers, max_inflight=32)
            continue
        der = ssl.PEM_cert_to_DER_cert(cert.read_text())
        peers.append(dict(role=role, node=node, address=addr, capabilities=17 if role == "msg" and routed else 6 if role == "file" else 8 if node in ("issuer", "msg-issuer") else 1,
                          fingerprint=hashlib.sha256(der).hexdigest()))
        file = tmp / (node + ".json")
        addresses = [bind, backup[0]] if backup else [bind]
        if split_clients and node in ("gate-1", "file-2"):
            addresses.reverse()
        file.write_text(json.dumps(dict(settings, node=node, seeds=addresses, server_name="localhost")))
        clients[node] = {"PRIVCHAT_DIRECTORY_CLIENT": str(file)}
    if projection:
        server["projection_bind"] = projection
        for i in range(1, len(voters) + 1):
            clients[str(i)]["PRIVCHAT_REMOTE_MODERATION"] = "plan"
            clients[str(i)]["PRIVCHAT_PROJECTION_SEEDS"] = json.dumps([projection, backup[1]] if backup else [projection])
    if backup:
        (tmp/"backup.json").write_text(json.dumps(standby))
    (tmp / "logic.json").write_text(json.dumps(server))
    return clients


class NoticeHandoff:
    """Keep one real direct ACK pending through coordinator death."""

    def __init__(self, sql, directory):
        self.sql = sql
        self.directory = directory
        sql("""
            CREATE FUNCTION fixture_hold_notice() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF NEW.notify_due IS NOT NULL AND EXISTS (
                    SELECT 1 FROM privchat_commit_log l WHERE l.server_msg_id=NEW.server_message_id
                      AND l.content->>'content' LIKE 'notice-ack-%'
                ) THEN
                    NEW.notify_due := 9223372036854775807;
                END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER hold_notice BEFORE INSERT ON privchat_message_delivery_receipts
            FOR EACH ROW EXECUTE FUNCTION fixture_hold_notice();""")
        (directory / "probe-notices").touch()

    def held(self):
        key = (self.directory / "notice-message").read_text()
        if not re.fullmatch(r"[1-9]\d{0,19}\|[1-9]\d{0,18}", key):
            raise ValueError("invalid notification key")
        self.key = key
        self.mid = key.split("|")[1]
        self.at = self.sql(f"""
            SELECT r.delivered_at FROM privchat_message_delivery_receipts r
            JOIN privchat_commit_log l ON l.server_msg_id=r.server_message_id
            WHERE r.server_message_id={self.mid} AND r.receipt_type='delivered'
              AND l.content->>'content' LIKE 'notice-ack-%'
              AND r.notify_due=9223372036854775807 AND r.notify_attempts=0
              AND r.notify_sent IS NULL AND r.notify_pts=l.pts AND r.sender_id=l.sender_id""")
        return bool(re.fullmatch("[1-9][0-9]{0,18}", self.at))

    def release(self):
        changed = self.sql(f"""
            WITH released AS (
                UPDATE privchat_message_delivery_receipts SET notify_due=0
                WHERE server_message_id={self.mid} AND receipt_type='delivered'
                  AND notify_due=9223372036854775807 AND notify_attempts=0
                  AND delivered_at={self.at} AND notify_sent IS NULL
                RETURNING server_message_id
            ) SELECT count(*) FROM released""")
        if changed != "1":
            raise ValueError("notification missing or claimed before handoff")

    def completed(self, leader):
        if (self.directory / "notice-received").read_text() != f"{self.key}|{self.at}":
            raise ValueError("wrong SDK delivery notification")
        return self.sql(f"""
            SELECT o.node FROM fixture_notice_owner o
            JOIN privchat_message_delivery_receipts r ON r.server_message_id=o.mid
            WHERE o.mid={self.mid} AND r.receipt_type='delivered' AND r.delivered_at={self.at}
              AND r.notify_sent IS NOT NULL AND r.notify_attempts>0 AND r.notify_due IS NULL
              AND r.notify_owner IS NULL AND r.notify_batch IS NULL""") == str(leader)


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
                CREATE TABLE fixture_notice_owner(mid bigint PRIMARY KEY, node text, lease uuid);
                CREATE FUNCTION fixture_check_notice() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF current_setting('application_name') <> 'logic-planner' THEN
                        RAISE EXCEPTION 'unexpected embedded notification worker';
                    END IF;
                    IF NEW.notify_sent IS NOT NULL AND OLD.notify_owner IS NOT NULL THEN
                        INSERT INTO fixture_notice_owner
                        SELECT NEW.server_message_id, s.node, s.lease_id
                        FROM privchat_service_slots s JOIN privchat_raft_projector p
                          ON p.cluster=s.cluster AND p.node::text=s.node AND p.slot=1
                        WHERE s.cluster='fixture' AND s.role=2 AND s.lease_id=OLD.notify_owner
                          AND NOT s.draining AND NOT s.retired AND (s.ready & 1)=1
                          AND s.expires_at>statement_timestamp();
                    END IF;
                    RETURN NEW;
                END $$;
                CREATE TRIGGER check_notice BEFORE UPDATE OF notify_batch ON privchat_message_delivery_receipts
                FOR EACH ROW EXECUTE FUNCTION fixture_check_notice();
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
                CREATE TABLE fixture_join_target(channel_id bigint PRIMARY KEY);
                CREATE SEQUENCE fixture_join_previews;
                CREATE TABLE fixture_join_writer(channel_id bigint PRIMARY KEY, writer text);
                CREATE FUNCTION require_logic_projection() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                    IF EXISTS(SELECT 1 FROM fixture_join_target WHERE channel_id=NEW.channel_id) THEN
                        -- Sequence advances survive rollback, ordinary evidence rows do not.
                        IF current_setting('application_name')='logic-planner' THEN
                            PERFORM nextval('fixture_join_previews');
                        ELSIF current_setting('application_name')<>'logic-projector' THEN
                            RAISE EXCEPTION 'unexpected join writer';
                        END IF;
                        INSERT INTO fixture_join_writer VALUES (NEW.channel_id,current_setting('application_name'));
                        RETURN NEW;
                    END IF;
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
        if scenario == "soak":
            assert len(self.owners) == 1
            assert int(self.sql("SELECT count(*) FROM privchat_commit_log")) >= 100
            print("PASS independent Logic and two File owners", flush=True)
            return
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
                         AND r.delivered_at>0 AND r.created_at=r.delivered_at AND r.notify_pts=m.pts
                         AND (r.notify_due IS NULL)=(r.notify_sent IS NOT NULL)
                         AND (r.notify_owner IS NULL)=(r.notify_batch IS NULL)
                         AND ((r.notify_sent IS NULL AND o.mid IS NULL) OR
                             (r.notify_sent IS NOT NULL AND r.notify_attempts>0
                              AND r.notify_batch IS NULL AND o.node=p.node))),
                       count(o.mid)
                FROM privchat_message_delivery_receipts r
                JOIN privchat_commit_log l ON l.server_msg_id=r.server_message_id
                LEFT JOIN fixture_notice_owner o ON o.mid=r.server_message_id
                LEFT JOIN privchat_raft_projector p ON p.slot=1
                LEFT JOIN privchat_messages m ON m.message_id=l.server_msg_id AND m.channel_id=l.channel_id
                LEFT JOIN privchat_channels c ON c.channel_id=m.channel_id
                WHERE l.content->>'content' LIKE 'gate-load-%' AND r.receipt_type='delivered'""")
            total, unique, valid, sent = map(int, receipts.split("|"))
            assert 0 < sent <= total == unique == valid <= 400, "invalid first delivery acknowledgments"
            print("remote first delivery receipts", total, flush=True)
            print("remote notice handoffs", sent, flush=True)
            print("remote projection verified durable burst", count, flush=True)
            return
        assert scenario == "crash"
        # The lost-ACK message must have gone through remote device admission.
        # A projected message alone would also pass with local SQL admission.
        permits = self.sql("""
            SELECT count(*),count(*) FILTER (WHERE p.gid IS NULL)
            FROM privchat_commit_log c
            JOIN public.privchat_raft_admission_requests a
              ON a.channel_id=c.channel_id AND c.server_msg_id=ANY(a.message_ids)
            JOIN public.privchat_raft_admission_payloads b ON b.request_id=a.request_id
              AND octet_length(b.digests)=32*cardinality(a.message_ids)
            LEFT JOIN pg_catalog.pg_prepared_xacts p ON p.database=current_database() AND p.gid=a.gid
            WHERE c.content->>'content' LIKE 'restart-ack-%'""")
        assert permits == "1|1", "missing, duplicate or unreleased device permit"
        first, second = self.owners
        assert first[0] != second[0] and first[2] != second[2]
        assert all(a < b for a, b in zip(first[1], second[1]))
        evidence = self.sql("""
            SELECT e.node,e.term,e.boot FROM fixture_projection_evidence e
            JOIN privchat_commit_log c USING(id)
            WHERE c.content->>'content' LIKE 'restart-ack-%'""")
        assert evidence == f"{second[0]}|{second[1][0]}|{second[2]}"
        print("remote projection verified", json.dumps([first[:2], second[:2]]), flush=True)


LOGIN_VERIFIED = "remote login audit planned and projected"


def verify_history_session(log, offset):
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    prefix = rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: "
    for query in (
        rb"SELECT count\(\*\) FROM privchat_login_logs WHERE TRUE AND user_id=\$1[ \t]*$",
        rb"SELECT log_id,user_id,device_id,device_type,device_name,ip_address,status,risk_score,"
        rb"is_new_device,is_new_location,created_at FROM privchat_login_logs WHERE TRUE AND user_id=\$1"
        rb" ORDER BY created_at DESC, log_id DESC LIMIT \$2 OFFSET \$3[ \t]*$",
        rb"SELECT \* FROM privchat_login_logs WHERE log_id=\$1[ \t]*$",
    ):
        match = re.search(prefix + query, data)
        if not match:
            raise ValueError("missing Logic login history query")
        data = data[match.end():]


def verify_login_session(log, offset):
    # Never export token identifiers, addresses or bind parameters.
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    prefix = rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: "
    for statement in (
        rb"SELECT \* FROM privchat_login_logs WHERE token_jti=\$1 ORDER BY log_id LIMIT 1[ \t]*$",
        rb"SELECT nextval\('privchat_login_logs_log_id_seq'\),now_millis\(\),",
        rb"INSERT INTO privchat_login_logs\s+\(log_id,user_id,device_id,token_jti,",
    ):
        match = re.search(prefix + statement, data)
        if not match:
            raise ValueError("missing Logic login preparation after handoff")
        data = data[match.end():]


def verify_preference_session(log, offset):
    # Match only the statement prefix. Bind arguments can contain personal data.
    statement = re.compile(
        rb"^([^ \t]*)[ \t]+LOG:[ \t]+execute [^:\n]+: "
        rb"(SELECT CASE WHEN COALESCE\(CASE|INSERT INTO privchat_user_channels AS u)[ \t]*$"
    )
    events = []
    with log.open("rb") as stream:
        stream.seek(offset)
        for line in stream:
            match = statement.match(line)
            if match:
                events.append((match[1], match[2].startswith(b"SELECT")))
    read = (b"logic-planner", True)
    write = (b"logic-projector", False)
    # Visible retry, pin/mute/hide/reopen with retries, then hide again.
    if events != [read] + [read, write, read] * 4 + [read, write]:
        raise ValueError("invalid preference planning or projection sequence")


def verify_device_writer(log, role):
    queries = log.read_bytes()
    operations = [rb"INSERT /\* device registration \*/ INTO privchat_devices"]
    if role == b"logic-planner":
        operations.append(rb"UPDATE /\* device activity \*/ privchat_devices")
    for operation in operations:
        writers = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: " + operation, queries)
        if not writers or set(writers) != {role}:
            raise ValueError(f"missing or unexpected device writer for {operation!r}")


def verify_device_session_reader(log, role):
    readers = re.findall(
        rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* device session fence \*/ session_version,session_state"
        rb"\s+FROM privchat_devices WHERE user_id=\$1 AND device_id=\$2[ \t]*$", log.read_bytes())
    if not readers or set(readers) != {role}:
        raise ValueError("device session query missing or read outside Logic")


def verify_presence_session(log, role):
    writers = re.findall(
        rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+(?:execute [^:\n]+|statement):\s*INSERT INTO (?:public\.)?privchat_user_last_seen\b",
        log.read_bytes())
    if not writers or set(writers) != {role}:
        raise ValueError(f"presence write missing or outside Logic: {set(writers)!r}")


def verify_direct_policy_session(log, role):
    queries = log.read_bytes()
    readers = re.findall(
        rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* relationship direct policy \*/",
        queries)
    if not readers or set(readers) != {role}:
        raise ValueError("direct send policy missing or read outside Logic")
    combined = re.findall(
        rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* relationship direct policy \*/ p\.\*,"
        rb"\s+CASE WHEN NOT \(p\.assistant OR p\.incoming OR p\.outgoing OR p\.friends OR p\.removed\)"
        rb"\s+THEN \(SELECT privacy_settings FROM privchat_users WHERE user_id=\$2\)", queries)
    if combined != readers:
        raise ValueError("direct policy missing recipient privacy decision")
    if b"SELECT user_type FROM privchat_users WHERE user_id IN ($1,$2)" in queries:
        raise ValueError("separate direct send user type lookup")


def verify_channel_sync_session(log, offset):
    with log.open("rb") as stream:
        stream.seek(offset)
        queries = stream.read()
        roles = re.findall(
            rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* channel entity page \*/", queries)
        searches = re.findall(
            rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* account search \*/", queries)
        details = re.findall(
            rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* account detail \*/", queries)
        friends = re.findall(
            rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* friendship page \*/", queries)
        profiles = re.findall(
            rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* related profile page \*/", queries)
    for query, minimum in ((b"pending", 1), (b"blocks", 2)):
        pattern = rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* relationship " + query + rb" \*/"
        readers = re.findall(pattern, queries)
        if len(readers) < minimum or set(readers) != {b"logic-planner"}:
            raise ValueError("unexpected or missing relationship list reader")
    policies = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT /\* relationship policy \*/", queries)
    if len(policies) < 2 or set(policies) != {b"logic-planner"}:
        raise ValueError("unexpected relationship policy reader or missing checks")
    for operation in (rb"INSERT /\* relationship block \*/", rb"DELETE /\* relationship unblock \*/"):
        writers = re.findall(rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: " + operation, queries)
        if set(writers) != {b"logic-planner"}:
            raise ValueError("unexpected relationship SQL writer or missing operation")
    if len(searches) < 2 or set(searches) != {b"logic-planner"}:
        raise ValueError("missing account search planner reads")
    if len(details) < 2 or set(details) != {b"logic-planner"}:
        raise ValueError("missing account detail planner reads")
    if not friends or set(friends) != {b"logic-planner"}:
        raise ValueError("missing friend sync planner reads")
    if len(profiles) < 3 or set(profiles) != {b"logic-planner"}:
        raise ValueError("missing profile sync planner reads")
    # The SDK may also request pages while the probe is running.
    if len(roles) < 2 or set(roles) != {b"logic-planner"}:
        raise ValueError("missing channel sync planner reads")


def verify_privacy_session(log, offset):
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    statement = (rb"(?m)^logic-planner LOG:\s+execute [^:\n]+: SELECT sync_version, "
                 rb"nextval\('public\.privchat_user_entity_sync_version_seq'\),\s+"
                 rb"public\.now_millis\(\), COALESCE\(privacy_settings, '\{\}'::jsonb\) "
                 rb"\|\| \$2::jsonb\s+FROM public\.privchat_users WHERE user_id=\$1\s*$")
    if not re.search(statement, data):
        raise ValueError("missing Logic privacy plan after handoff")


def verify_position_session(log, offset):
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    statement = (rb"(?m)^logic-planner LOG:\s+execute [^:\n]+: SELECT COALESCE\(p.current_pts,0\)\+1,"
                 rb"nextval\('public\.privchat_commit_log_id_seq'\)\s+FROM public\.privchat_channels c "
                 rb"LEFT JOIN public\.privchat_channel_pts p USING\(channel_id\)\s+"
                 rb"WHERE c\.channel_id=\$1 AND c\.membership_version=\$2\s*$")
    if not re.search(statement, data):
        raise ValueError("missing remote timeline position after Logic handoff")


SESSION_FENCE = (rb"(?m)^logic-planner LOG:\s+execute [^:\n]+: SELECT session_state=0 AND session_version=\$3"
                 rb"\s+FROM privchat_devices WHERE user_id=\$1 AND device_id=\$2 FOR SHARE\s*$")

CLAIM_VERIFIED = "remote claim rechecked across device fence"


def verify_submit_receipt_reader(log):
    # Match a single prepared execution, never a startup probe or a SQL parameter.
    executions = re.findall(
        rb"(?m)^([^ \t\n]*) LOG:[ \t]+execute [^:\n]+:[ \t]*(?:\n[ \t]+)?SELECT r\.server_msg_id, r\.pts, r\.channel_id, r\.channel_type, r\.decision,"
        rb"(?:\n[ \t]+[^\n]*){1,14}?\n[ \t]+FROM privchat_client_msg_registry r"
        rb"\n[ \t]+WHERE r\.sender_id = \$1 AND r\.device_id = \$2 AND r\.local_message_id = \$3[ \t]*$",
        log.read_bytes(),
    )
    if not executions or set(executions) != {b"logic-messages"}:
        raise ValueError("missing or misrouted standalone submit receipt read")


def verify_claim_session(log, offset):
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    # Only continuation lines from the same prepared statement may supply
    # the join and key. No parameter values are logged or exported.
    query = (
        rb"(?m)^logic-planner LOG:[ \t]+execute [^:\n]+: SELECT r\.channel_id,r\.channel_type,r\.server_msg_id,r\.pts,r\.decision,"
        rb"(?:\n[ \t]+[^\n]*){1,8}?\n[ \t]+FROM privchat_client_msg_registry r LEFT JOIN privchat_messages m"
        rb"\s+ON m\.message_id=r\.server_msg_id AND m\.channel_id=r\.channel_id"
        rb"\s+AND m\.sender_id=r\.sender_id AND m\.pts=r\.pts AND m\.local_message_id=r\.local_message_id"
        rb"\s+WHERE r\.sender_id=\$1 AND r\.device_id=\$2 AND r\.local_message_id=\$3 LIMIT 2[ \t]*$"
    )
    claims = list(re.finditer(query, data))
    if len(claims) < 2:
        raise ValueError("missing Logic claim recheck after handoff")
    if not re.search(SESSION_FENCE, data[claims[0].end():claims[-1].start()]):
        raise ValueError("missing session fence between Logic claim reads")


HEADS_VERIFIED = "remote channel heads verified"
HISTORY_VERIFIED = "remote SDK history recovered via Logic"


def verify_sdk_history(log, offset, output):
    # Match executions from this SDK invocation only. Never include SQL or
    # untrusted SDK output in a failure message.
    if output.splitlines().count("PASS SDK authorized PTS and committed history window") != 1:
        raise ValueError("missing or duplicate SDK history check")
    verify_history_queries(log, offset, b"logic-channels")


def verify_history_queries(log, offset, role):
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    prefix = rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+:\s+"
    for name, minimum, statement in (
        ("heads", 1, rb"SELECT c\.channel_id, COALESCE\(p\.current_pts, 0\)\s+FROM privchat_channels c LEFT JOIN privchat_channel_pts p"),
        ("difference", 1, rb"WITH visible_difference AS MATERIALIZED \(\s+SELECT COALESCE\(\$4::bigint,p\.current_pts,0\) AS head,"),
        ("window", 2, rb"WITH pivot AS MATERIALIZED \(\s+SELECT c\.server_latest_message_pts,c\.server_latest_message_id,"),
        ("search", 1, rb"SELECT message_id, channel_id, sender_id, message_type, content, created_at\s+FROM privchat_messages m\s+WHERE privchat_search_tokens\(m\.content\)"),
    ):
        readers = re.findall(prefix + statement, data)
        if len(readers) < minimum or set(readers) != {role}:
            raise ValueError(f"missing or unexpected {name} reader")


def verify_heads_session(log, offset):
    # Only consider statements after the replacement coordinator was ready.
    # Bound parameters remain disabled, including on the promoted primary.
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    statement = (
        rb"(?m)^logic-planner LOG:\s+execute [^:\n]+: SELECT c\.channel_id, COALESCE\(p\.current_pts, 0\)"
        rb"\s+FROM privchat_channels c LEFT JOIN privchat_channel_pts p USING\(channel_id\)"
        rb"\s+WHERE c\.channel_id=ANY\(\$1\) AND"
        rb"\s+\(\(c\.channel_type=0 AND \$2 IN \(c\.direct_user1_id,c\.direct_user2_id\)\) OR"
        rb"\s+\(c\.channel_type=1 AND EXISTS\(SELECT 1 FROM privchat_group_members m"
        rb"\s+WHERE m\.group_id=c\.group_id AND m\.user_id=\$2 AND m\.left_at IS NULL\)\)\)\s*$"
    )
    if not re.search(statement, data):
        raise ValueError("missing Logic channel visibility query after coordinator handoff")


def verify_receipt_session(log, offset):
    # Only the dedicated planner session logs prepared statements. Never
    # copy the fixture's PostgreSQL log or any parameter values to reports.
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    if not re.search(SESSION_FENCE, data):
        raise ValueError("missing remote receipt session check after handoff")


PG_PROMOTED = "promoted PostgreSQL preserved leases grants and receipt before replay"


def verify_projection_log(lines, *, promotion=False, catalog=False):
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
    expected = [f"Raft leader {leaders[0]}", "remote File owners 2 bytes each 65536 published 0 claimed 0",
                "remote Logic replaced and leases renewed", LOGIN_VERIFIED, "remote system senders verified", "remote direct lookup verified", "remote login history verified", "remote channel entity sync verified", "remote preferences replicated", "remote login notice pending before crash", "remote privacy plan applied", "remote notice held", "remote timeline position verified", "quorum applied, PostgreSQL projection pending",
                "remote File owners 2 bytes each 131072 published 1 claimed 1",
                f"Raft leader {leaders[1]}", "replayed unread ", "remote File owners 2 bytes each 196608 published 3 claimed 3", CLAIM_VERIFIED, HEADS_VERIFIED, HISTORY_VERIFIED, "remote notice delivered by ",
                "remote receipt session verified", "remote login audit preserved", "remote preferences recovered", "PASS system notice retry preserves one committed message and rejects conflicts", "remote system sender demotion fenced", "remote direct repair replicated", "remote system senders recovered", "remote direct lookup recovered", "remote login history recovered", "remote login notice committed after crash", "remote privacy recovered", recovery,
                "two consecutive idle samples on 3 processes",
                "identical applied prefixes across all voters through ", marker,
                "PASS remote join planning rolled back before Logic projection",
                "PASS admin join committed notice, PTS and post-join recipients",
                "PASS message counts match PostgreSQL UTC calendar windows",
                "PASS Logic retention after writer replacement preserves live and business keys",
                "identical applied prefixes across all voters through "]
    if promotion:
        expected.insert(expected.index("quorum applied, PostgreSQL projection pending") + 1, PG_PROMOTED)
    if [line for line in lines if line.startswith("promoted PostgreSQL")] != ([PG_PROMOTED] if promotion else []):
        raise ValueError("invalid PostgreSQL promotion evidence")
    if ([line for line in lines if line.startswith("remote File ")] !=
            [line for line in expected if line.startswith("remote File ")]):
        raise ValueError("invalid File recovery evidence")
    from raft_recovery_release import positions, PREFIX
    vectors = positions(lines, 2)
    if catalog:
        switches = [line for line in lines if line.startswith("File handoff coordinator")]
        if len(switches) != 1 or switches[0] not in {
                f"File handoff coordinator {leaders[1]} {candidate}"
                for candidate in (1, 2, 3) if candidate != leaders[1]}:
            raise ValueError("missing second coordinator change during SDK upload")
        expected.extend([switches[0], "PASS whole upload preflight miss and hit",
                         "PASS SDK chunked upload resume metadata and dedup through Msg",
                         "PASS SDK upload token and offset survived coordinator change",
                         PREFIX, "PASS replacement Msg issued SDK upload with one File owner down",
                         PREFIX])
        if len(vectors) != 4 or vectors[1] == vectors[2] or vectors[2] == vectors[3]:
            raise ValueError("missing voter progress after File or catalog probes")
    if len(vectors) != (4 if catalog else 2) or vectors[0] == vectors[1]:
        raise ValueError("missing voter progress after the administrative join")
    # Compare after recovery, administrative join, SDK upload and catalog probes. Match each
    # occurrence in order even though both use the same log prefix.
    actual = [line for line in lines if line.startswith(tuple(expected))]
    if len(actual) != len(expected) or any(
            not (line.startswith(value) if value in (PREFIX, recovery, marker, "replayed unread ",
                                                      "remote notice delivered by ") else line == value)
            for line, value in zip(actual, expected)):
        raise ValueError("out-of-order projection evidence")
    if [line for line in lines if line.startswith("remote preferences")] != [
            "remote preferences replicated", "remote preferences recovered"]:
        raise ValueError("invalid preference handoff evidence")
    if lines.count("remote Logic replaced and leases renewed") != 1:
        raise ValueError("missing Logic replacement")
    if lines.count("remote notice held") != 1 or lines.count(f"remote notice delivered by {leaders[1]}") != 1:
        raise ValueError("missing replacement delivery")
    if [line for line in lines if line.startswith(("remote login history", "remote direct lookup", "remote direct repair", "remote system sender"))] != [
            "remote system senders verified", "remote direct lookup verified", "remote login history verified", "remote system sender demotion fenced", "remote direct repair replicated", "remote system senders recovered", "remote direct lookup recovered", "remote login history recovered"]:
        raise ValueError("invalid login history evidence")
    if lines.count(LOGIN_VERIFIED) != 1 or lines.count("remote login audit preserved") != 1:
        raise ValueError("invalid login evidence")
    if lines.count(CLAIM_VERIFIED) != 1:
        raise ValueError("invalid claim evidence")
    if lines.count(HEADS_VERIFIED) != 1 or lines.count(HISTORY_VERIFIED) != 1:
        raise ValueError("invalid channel head evidence")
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
    return dict(owners=rows[0], recovery_s=times[0], logic_failover=True, pg_failover=promotion, remote_login=True, remote_history=True, remote_direct_lookup=True, remote_direct_repair=True, remote_preferences=True, remote_entity_sync=True, remote_system_senders=True, remote_login_notice=True, remote_privacy=True, remote_position=True, remote_claim=True, remote_heads=True, remote_receipt=True, remote_notice=True, file_owners=2, claimed_files=3)


class PromotionAudit:
    """Compare committed state before any client can reach the promoted database."""

    leases = """SELECT role,node,generation,lease_id FROM privchat_service_slots
                WHERE cluster='fixture' ORDER BY role,node"""
    files = """SELECT file_id,node,identity,callback_sha256,expires_at,sealed IS NULL
               FROM privchat_file_publication_grants WHERE cluster='fixture' ORDER BY file_id"""

    def __init__(self, sql, notice, tag, *, msg_issuer=False):
        self.pending = f"SELECT count(*) FROM privchat_commit_log WHERE content->>'content'='{tag}'"
        self.receipt = f"""SELECT delivered_at,notify_pts,notify_due FROM privchat_message_delivery_receipts
                           WHERE server_message_id={notice.mid} AND receipt_type='delivered'"""
        self.snapshot = [sql(q) for q in (self.leases, self.files, self.receipt)]
        assert [len(v.splitlines()) for v in self.snapshot] == [9 if msg_issuer else 8, 2, 1]
        assert sum(row.startswith("4|msg-issuer|") for row in self.snapshot[0].splitlines()) == int(msg_issuer)
        assert self.snapshot[2].split("|")[0] == notice.at
        assert sql("SELECT sync_state FROM pg_stat_replication WHERE state='streaming'") == "sync"
        assert sql(self.pending) == "0"

    def check(self, direct):
        if self.snapshot != [direct(q) for q in (self.leases, self.files, self.receipt)]:
            raise ValueError("physical replication lost committed state")
        assert direct(self.pending) == "0"
        # Physical replication can advance sequence values by a WAL reservation.
        # Count subsequent attempts relative to the isolated promoted server.
        self.grants = int(direct("SELECT last_value FROM fixture_grant_attempt"))
        self.faults = int(direct("SELECT last_value FROM fault_once"))
        assert self.grants >= 3 and self.faults >= 1
        print(PG_PROMOTED, flush=True)


# Retain unmatched keys and receipts. An inner join can silently discard
# a damaged pair on both replicas while another healthy row passes.
LOGIN_NOTICE_AUDIT = """WITH pairs AS (
             SELECT l.log_id,l.user_id,d.message_id,m.pts,l.notification_sent_at,
                    (l.is_new_device AND l.notification_sent AND
                     l.notification_sent_at=m.created_at AND m.pts IS NOT NULL) IS TRUE AS valid
             FROM (SELECT * FROM privchat_login_logs WHERE notification_method='system') l
             FULL JOIN (SELECT * FROM privchat_message_dedup
                        WHERE dedup_key LIKE 'service-notice:login:%') d
               ON d.dedup_key='service-notice:login:'||l.log_id
             LEFT JOIN privchat_messages m ON m.message_id=d.message_id
           )
           SELECT log_id,user_id,message_id,pts,notification_sent_at FROM pairs
           WHERE NOT EXISTS (SELECT 1 FROM privchat_login_notices)
             AND NOT EXISTS (SELECT 1 FROM pairs WHERE NOT valid)
             AND NOT EXISTS (SELECT message_id FROM pairs GROUP BY message_id HAVING count(*)>1)
           ORDER BY log_id"""


class SoakHA:
    """Check both directory writers and the physical standby on a finite WAL prefix."""

    def __init__(self, sql, direct):
        self.sql, self.direct = sql, direct
        sql("""
            CREATE TABLE fixture_directory_writers(
                role smallint, node text, writer text, expiry timestamptz, PRIMARY KEY(role,node));
            CREATE FUNCTION fixture_record_directory() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO fixture_directory_writers VALUES
                    (NEW.role, NEW.node, current_setting('application_name'), NEW.expires_at)
                ON CONFLICT(role,node) DO UPDATE SET writer=excluded.writer,expiry=excluded.expiry;
                RETURN NEW;
            END $$;
            CREATE TRIGGER track_directory AFTER INSERT OR UPDATE OF expires_at
            ON privchat_service_slots FOR EACH ROW EXECUTE FUNCTION fixture_record_directory()""")

    def sample(self):
        from gate_msg_acceptance import until
        # Keep the lease diagnosis and verdict in the same observation.
        # A second query can race a renewal or a directory handoff.
        sample = self.sql("""
            SELECT CASE
                     WHEN w.node IS NULL THEN '!untracked'
                     WHEN s.retired THEN '!retired'
                     WHEN s.draining THEN '!draining'
                     WHEN s.expires_at IS DISTINCT FROM w.expiry THEN '!stale-writer'
                     WHEN s.expires_at <= clock_timestamp() THEN '!expired'
                     WHEN s.expires_at IS NULL OR s.retired IS NULL OR s.draining IS NULL
                       THEN '!unknown'
                     WHEN w.writer LIKE '!%' THEN 'unexpected:' || w.writer
                     ELSE w.writer
                   END, s.role, s.node
            FROM privchat_service_slots s LEFT JOIN fixture_directory_writers w USING(role,node)
            WHERE s.cluster='fixture' AND s.role IN (1,2,3)
            ORDER BY w.writer,s.role,s.node""").splitlines()
        active = [row for row in sample if not row.startswith("!")]
        expected = [
            "directory-a|1|gate-0", "directory-a|2|1", "directory-a|2|2", "directory-a|2|3",
            "directory-a|3|file-1", "directory-b|1|gate-1", "directory-b|3|file-2"]
        if active != expected:
            from collections import Counter
            missing = list((Counter(expected) - Counter(active)).elements())
            extra = list((Counter(active) - Counter(expected)).elements())
            inactive = [row for row in sample if row.startswith("!")]
            owners = sorted({row.split("|")[0] for row in active})
            raise ValueError(f"directory lease mismatch: live={len(active)}/7 owners={owners} "
                             f"missing={missing} unexpected={extra} inactive={inactive}")
        writers = "\n".join(active)
        if self.sql("SELECT sync_state FROM pg_stat_replication WHERE state='streaming'") != "sync":
            raise ValueError("PostgreSQL synchronous standby unavailable")
        target = int(self.sql("SELECT pg_wal_lsn_diff(pg_current_wal_flush_lsn(),'0/0')::bigint"))

        def replay():
            value = self.direct("""SELECT pg_wal_lsn_diff(pg_last_wal_replay_lsn(),'0/0')::bigint
                                   WHERE pg_is_in_recovery()""")
            if not value:
                raise ValueError("expected a physical standby")
            return int(value) if int(value) >= target else None

        return dict(directory_leases=[writers.count("directory-a|"), writers.count("directory-b|")],
                    flush=target, replay=until(replay, 10))

    def finish(self):
        self.sample()
        # Verify the same committed file identities, including claims and bindings.
        query = """SELECT u.file_id,u.object_id,u.uploader_id,u.claim_key_hash,u.callback_sha256,g.sealed
                   FROM privchat_file_uploads u
                   LEFT JOIN privchat_file_publication_grants g USING(file_id)
                   ORDER BY u.file_id"""
        rows = self.sql(query)
        if len(rows.splitlines()) != 7 or rows != self.direct(query):
            raise ValueError("standby upload rows differ")
        notices = self.sql(LOGIN_NOTICE_AUDIT)
        if not notices or notices != self.direct(LOGIN_NOTICE_AUDIT):
            raise ValueError("login notices missing, pending or inconsistent on standby")
        print("PASS drained login notices match synchronous standby", flush=True)
        print("PASS two active Logic writers and synchronous standby with seven file rows", flush=True)


def gate_routes(root, gate):
    """Only a complete pool line commits a registration. Slot order can change."""
    data = (root/f"gate-{gate}.log").read_bytes()
    lines = data.rpartition(b"\n")[0].decode(errors="replace").splitlines()
    prefix = f"Gate gate-{gate} registered at "
    routes, ended, live = [], [], {}
    term = addr = None
    count = 0
    for line in lines:
        if re.fullmatch(r"Msg topology term=[1-9][0-9]*", line):
            term, addr = int(line.split("=")[1]), None
        elif line.startswith(prefix):
            addr = line[len(prefix):]
        elif match := re.fullmatch(r"Gate pool active=([12]) slot=([01])", line):
            if not term or not addr:
                raise ValueError("missing registration identity")
            count, slot = int(match[1]), int(match[2])
            live[slot] = (term, addr)
            routes.append((term, addr, slot))
            term = addr = None
        elif line.startswith("Gate link ended "):
            match = re.fullmatch(r"Gate link ended slot=([01]) reason=([a-z_]+)", line)
            if not match:
                raise ValueError("malformed Gate link event")
            slot = int(match[1])
            ended.append((slot, match[2]))
            live.pop(slot, None)
    return routes, ended, live, count


def withdraw_follower(root, sql, endpoints, leader, registered):
    """Suppress only one readiness bit on real renewals in the disposable cluster."""
    from gate_msg_acceptance import until
    followers = [i for i in range(1, 4) if i != leader]
    removed = followers[0]
    selected = endpoints[removed - 1]
    expected = {endpoints[i - 1] for i in followers}
    terms, slots = set(), {}
    for gate in range(2):
        routes, ended, live, count = gate_routes(root, gate)
        if ended or len(routes) != 2 or count != 2 or {addr for _, addr in live.values()} != expected:
            raise ValueError("missing initial follower pool")
        slots[gate] = next(slot for _, addr, slot in routes if addr == selected)
        terms.update(term for term, _, _ in routes)
    if len(terms) != 1:
        raise ValueError("initial Gate terms disagree")
    term, = terms
    # Let the real renewal assign the next sequence, expiry and directory
    # revision. Do not touch a coordinator lease or the persisted voter state.
    sql(f"""CREATE FUNCTION fixture_hold_ingress() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN NEW.ready := 0; RETURN NEW; END $$;
            CREATE TRIGGER hold_ingress BEFORE UPDATE OF ready ON privchat_service_slots
            FOR EACH ROW WHEN (NEW.cluster='fixture' AND NEW.role=2 AND NEW.node='{removed}'
              AND NEW.ready=16) EXECUTE FUNCTION fixture_hold_ingress()""")
    try:
        until(lambda: sql(f"""SELECT count(*) FROM privchat_service_slots
              WHERE cluster='fixture' AND role=2 AND node='{removed}' AND ready=0
              AND NOT draining AND NOT retired AND expires_at>clock_timestamp()""") == "1")
        def withdrawn():
            for gate in range(2):
                routes, ended, live, count = gate_routes(root, gate)
                if len(routes) != 2 or len(ended) > 1:
                    raise ValueError("unexpected reconnection while follower withdrawn")
                if not ended:
                    return False
                if ended != [(slots[gate], "directory_withdrawal")] or len(live) != 1:
                    raise ValueError("wrong slot withdrawn or unrelated transport failure")
            return True
        until(withdrawn)
    finally:
        sql("DROP TRIGGER hold_ingress ON privchat_service_slots; DROP FUNCTION fixture_hold_ingress()")
    until(registered)
    def restored():
        for gate in range(2):
            routes, ended, live, count = gate_routes(root, gate)
            if len(ended) != 1 or len(routes) > 3:
                raise ValueError("surviving Gate slot replaced")
            if len(routes) < 3:
                return False
            if routes[-1] != (term, selected, slots[gate]) or count != 2 or len(live) != 2:
                raise ValueError("wrong restored follower or term")
        return True
    until(restored)
    print("directory follower restored", leader, removed, term, flush=True)
    return term


def replacement_routes(root, endpoints, leader, previous_term, *, complete):
    expected = {addr for i, addr in enumerate(endpoints, 1) if i != leader}
    terms = set()
    for gate in range(2):
        routes, _, live, count = gate_routes(root, gate)
        if any(term > previous_term and addr not in expected for term, addr, _ in routes):
            raise ValueError("direct or stale endpoint after routed handoff")
        if not live:
            return False
        latest = max(t for t, _ in live.values())
        if latest <= previous_term:
            return False
        terms.add(latest)
        if complete and (count != 2 or {a for t, a in live.values() if t == latest} != expected):
            return False
    return terms.pop() if len(terms) == 1 else False


def verify_routed_handoff(lines, owners):
    """Require the same leader sequence as the independent projection audit."""
    leaders = [int(line.split()[-1]) for line in lines if line.startswith("Raft leader ")]
    evidence = [line for line in lines if line.startswith(("Raft leader ", "directory follower ",
                "directory replacement ", "remote projection verified "))]
    if len(leaders) != 2 or len(evidence) != 5 or leaders[0] == leaders[1] or not set(leaders) <= {1,2,3}:
        raise ValueError("invalid routed leader sequence")
    initial = re.fullmatch(r"directory follower restored ([123]) ([123]) ([1-9][0-9]*)", evidence[1])
    final = re.fullmatch(r"directory replacement pools ([123]) ([1-9][0-9]*)", evidence[3])
    if (not initial or not final or not evidence[4].startswith("remote projection verified ")
            or [int(initial[1]), int(final[1])] != leaders or initial[1] == initial[2]
            or int(final[2]) <= int(initial[3])):
        raise ValueError("wrong routed endpoints, sequence or term")
    # The topology follows the primary group. Other partitions can elect
    # in different terms, even when their elected node is the same.
    terms = [int(initial[3]), int(final[2])]
    if [(node, groups[0]) for node, groups in owners] != list(zip(leaders, terms)):
        raise ValueError("Gate topology disagrees with primary projection writer")
    return dict(withdrawn=int(initial[2]), terms=terms)


# Used by both standalone SDK acceptance and the live call delivery fixture.
CHANNEL_WRITER_GRANTS = """
GRANT SELECT(user_id,setting_key,value_json) ON privchat_user_settings TO channel_writer;
GRANT SELECT(channel_id,user_id,last_read_pts,sync_version,updated_at),
      INSERT(user_id,channel_id,last_read_pts,updated_at,sync_version),
      UPDATE(last_read_pts,last_read_message_id,updated_at,sync_version)
      ON privchat_channel_read_cursor TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_channel_read_cursor_sync_version_seq TO channel_writer;
GRANT UPDATE(unread_count) ON privchat_user_channels TO channel_writer;
-- PostgreSQL requires an UPDATE privilege for FOR SHARE / FOR UPDATE.
GRANT UPDATE(updated_at) ON privchat_channels,privchat_channel_pts TO channel_writer;
GRANT SELECT(channel_id,user_id,joined_pts,left_pts) ON privchat_channel_membership_interval TO channel_writer;
GRANT SELECT(event_id) ON privchat_message_dispatch_outbox TO channel_writer;
GRANT SELECT(event_id,user_id) ON privchat_message_dispatch_recipient TO channel_writer;
GRANT SELECT(id,pts,server_msg_id,local_message_id,channel_id,channel_type,message_type,content,
             server_timestamp,sender_id,sender_username,created_at,event_schema_version,canonical_event)
             ON privchat_commit_log TO channel_writer;
GRANT SELECT(channel_id,current_pts) ON privchat_channel_pts TO channel_writer;
GRANT SELECT(server_latest_message_pts,server_latest_message_id) ON privchat_channels TO channel_writer;
GRANT SELECT(message_id,channel_id,sender_id,pts,message_type,content,metadata,reply_to_message_id,
             created_at,deleted,revoked,revoked_at,revoked_by) ON privchat_messages TO channel_writer;
GRANT SELECT(user_id,username,display_name,avatar_url,user_type,status,updated_at,sync_version,phone,email,privacy_settings,qr_key) ON privchat_users TO channel_writer;
GRANT SELECT(user_id,device_id,device_type,device_name,device_model,os_version,app_version,session_version,session_state,last_active_at,last_ip,created_at,kicked_at,kicked_by_device_id,kicked_reason),
      INSERT(user_id,device_id,device_type,device_name,device_model,os_version,app_version,session_version,session_state,last_active_at,last_ip,created_at),
      UPDATE(device_type,device_name,device_model,os_version,app_version,session_version,session_state,last_active_at,last_ip,kicked_at,kicked_by_device_id,kicked_reason,updated_at)
      ON privchat_devices TO channel_writer;
GRANT SELECT,INSERT(jti,user_id,device_id,token_hash,session_version,expires_at,created_at),UPDATE(last_used_at,revoked_at,revoke_reason) ON privchat_refresh_tokens TO channel_writer;
GRANT SELECT,INSERT,UPDATE,DELETE ON privchat_user_last_seen TO channel_writer;
GRANT SELECT,INSERT,UPDATE,DELETE ON privchat_call_push_devices TO channel_writer;
GRANT SELECT(id,call_id,user_id,device_id,kind,expires_at,status,attempts,next_attempt_at),
      INSERT(call_id,user_id,device_id,kind,call_version,expires_at),
      UPDATE(status,attempts,next_attempt_at,last_error,call_version)
      ON privchat_call_push_outbox TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_call_push_outbox_id_seq TO channel_writer;
GRANT SELECT(id,user_id,device_id,platform,vendor,apns_armed,connected,push_token) ON privchat_user_devices TO channel_writer;
GRANT UPDATE(updated_at,create_source,create_source_id) ON privchat_channels TO channel_writer;
GRANT UPDATE(updated_at) ON privchat_users TO channel_writer;
GRANT SELECT(qr_key,allow_member_post,forbid_forward),UPDATE(allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,allow_member_post,forbid_forward,description,settings,max_members,updated_at) ON privchat_groups TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_group_sync_version_seq TO channel_writer;
GRANT SELECT(permissions),UPDATE(updated_at) ON privchat_group_members TO channel_writer;
GRANT SELECT(call_id,state,document),UPDATE(updated_at) ON privchat_calls TO channel_writer;
GRANT SELECT(user_id,device_id,app_id,status,token_first_used_at,log_id) ON privchat_login_logs TO channel_writer;
GRANT SELECT(key,value) ON privchat_platform_settings TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_friend_sync_version_seq TO channel_writer;
GRANT INSERT(user_id,friend_id,status,source,source_id,request_message,created_at,updated_at), UPDATE(status,source,source_id,request_message,updated_at,alias) ON privchat_friendships TO channel_writer;
GRANT INSERT(user_id,blocked_user_id,reason,created_at), UPDATE(reason), DELETE ON privchat_blacklist TO channel_writer;
GRANT SELECT(user_id,blocked_user_id,reason,created_at) ON privchat_blacklist TO channel_writer;
GRANT SELECT(user_id,bot_user_id,status) ON privchat_bot_follow TO channel_writer;
GRANT SELECT(user_id,friend_id,status,alias,request_message,source,source_id,created_at,updated_at,sync_version) ON privchat_friendships TO channel_writer;
GRANT SELECT(create_source,create_source_id) ON privchat_channels TO channel_writer;
GRANT SELECT(last_message_id,message_count,created_at,updated_at) ON privchat_channels TO channel_writer;
GRANT INSERT(channel_id,channel_type,direct_user1_id,direct_user2_id,create_source,create_source_id,created_at,updated_at,sync_version) ON privchat_channels TO channel_writer;
GRANT INSERT(channel_id,user_id,role,joined_at) ON privchat_channel_participants TO channel_writer;
GRANT INSERT(unread_count) ON privchat_user_channels TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_channels_channel_id_seq TO channel_writer;
GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,last_message_at,sync_version) ON privchat_channels TO channel_writer;
GRANT SELECT(group_id,status,name,description,avatar_url,owner_id,member_count,created_at,updated_at,sync_version,allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,max_members,settings) ON privchat_groups TO channel_writer;
GRANT SELECT(group_id,user_id,role,nickname,mute_until,joined_at,left_at,updated_at,sync_version) ON privchat_group_members TO channel_writer;
GRANT SELECT(channel_id,user_id,role,left_at,nickname,permissions,mute_until,joined_at) ON privchat_channel_participants TO channel_writer;
GRANT SELECT(channel_id,user_id,is_pinned,is_muted,is_hidden,unread_count,updated_at,sync_version),
      INSERT(channel_id,user_id,is_pinned,is_muted,is_hidden,updated_at,sync_version),
      UPDATE(is_pinned,is_muted,is_hidden,updated_at,sync_version) ON privchat_user_channels TO channel_writer;
GRANT USAGE ON SEQUENCE privchat_channel_entity_sync_version_seq TO channel_writer;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO channel_writer;
GRANT UPDATE(revision) ON privchat_service_directory TO channel_writer;
GRANT UPDATE(ready) ON privchat_service_slots TO channel_writer;
"""

# Expiry can update existing calls and queue effects, but cannot create a
# call, register devices, read provider tokens or dispatch an effect.
CALL_SWEEP_GRANTS = """
GRANT SELECT(component,revision,settings) ON privchat_component_config TO call_sweeper;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO call_sweeper;
GRANT UPDATE(revision) ON privchat_service_directory TO call_sweeper;
GRANT UPDATE(ready) ON privchat_service_slots TO call_sweeper;
GRANT SELECT(call_id,document,state,updated_at),UPDATE(document,state,updated_at) ON privchat_calls TO call_sweeper;
GRANT INSERT ON privchat_call_effects TO call_sweeper;
GRANT USAGE ON SEQUENCE privchat_call_effects_id_seq,privchat_call_push_outbox_id_seq TO call_sweeper;
GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id),UPDATE(updated_at) ON privchat_channels TO call_sweeper;
GRANT SELECT(group_id,user_id,role,mute_until,permissions,left_at),UPDATE(updated_at) ON privchat_group_members TO call_sweeper;
GRANT SELECT(group_id,status,all_muted,allow_member_post),UPDATE(updated_at) ON privchat_groups TO call_sweeper;
GRANT SELECT(user_id,device_id,session_version,session_state) ON privchat_devices TO call_sweeper;
GRANT SELECT(user_id,device_id,session_version) ON privchat_call_push_devices TO call_sweeper;
GRANT SELECT(call_id,user_id,device_id,kind,status,call_version),
      INSERT(call_id,user_id,device_id,kind,call_version,expires_at),
      UPDATE(status,last_error,call_version) ON privchat_call_push_outbox TO call_sweeper;
GRANT SELECT(call_id,expires_at),DELETE ON privchat_call_peer_events,privchat_call_peer_commands TO call_sweeper;
GRANT SELECT(call_id,bucket),DELETE ON privchat_call_peer_rates TO call_sweeper;
"""


def verify_call_sweep(log):
    # A candidate lookup happens only after the peer cleanup transaction
    # commits with the current Msg lease and writer lock.
    roles = re.findall(
        rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT call_id FROM privchat_calls "
        rb"WHERE state <> 'ended' ORDER BY updated_at,call_id LIMIT 100[ \t]*$", log.read_bytes())
    if not roles or set(roles) != {b"logic-sweep"}:
        raise ValueError("missing or unexpected call sweep role")


CALL_INVITE_GRANTS = """
GRANT SELECT(component,revision,settings) ON privchat_component_config TO call_inviter;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO call_inviter;
GRANT UPDATE(revision) ON privchat_service_directory TO call_inviter;
GRANT UPDATE(ready) ON privchat_service_slots TO call_inviter;
GRANT SELECT(call_id,document,state),INSERT(call_id,channel_id,document,state,updated_at) ON privchat_calls TO call_inviter;
GRANT INSERT ON privchat_call_effects TO call_inviter;
GRANT USAGE ON SEQUENCE privchat_call_effects_id_seq,privchat_call_push_outbox_id_seq TO call_inviter;
GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id),UPDATE(updated_at) ON privchat_channels TO call_inviter;
GRANT SELECT(group_id,user_id,role,mute_until,permissions,left_at),UPDATE(updated_at) ON privchat_group_members TO call_inviter;
GRANT SELECT(group_id,status,all_muted,allow_member_post),UPDATE(updated_at) ON privchat_groups TO call_inviter;
GRANT SELECT(user_id,device_id,session_version,session_state) ON privchat_devices TO call_inviter;
GRANT SELECT(user_id,device_id,session_version) ON privchat_call_push_devices TO call_inviter;
GRANT SELECT(call_id,user_id,device_id,kind,status,call_version),
      INSERT(call_id,user_id,device_id,kind,call_version,expires_at),
      UPDATE(status,last_error,call_version) ON privchat_call_push_outbox TO call_inviter;
GRANT SELECT,INSERT ON privchat_call_commands TO call_inviter;
GRANT SELECT(user_id,device_id,command_id) ON privchat_call_peer_commands TO call_inviter;
GRANT SELECT(user_id,blocked_user_id) ON privchat_blacklist TO call_inviter;
"""

CALL_MUTATION_GRANTS = """
GRANT SELECT(component,revision,settings) ON privchat_component_config TO call_mutator;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO call_mutator;
GRANT UPDATE(revision) ON privchat_service_directory TO call_mutator;
GRANT UPDATE(ready) ON privchat_service_slots TO call_mutator;
GRANT SELECT(call_id,document,state,updated_at),UPDATE(document,state,updated_at) ON privchat_calls TO call_mutator;
GRANT INSERT ON privchat_call_effects TO call_mutator;
GRANT USAGE ON SEQUENCE privchat_call_effects_id_seq,privchat_call_push_outbox_id_seq TO call_mutator;
GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id),UPDATE(updated_at) ON privchat_channels TO call_mutator;
GRANT SELECT(group_id,user_id,role,mute_until,permissions,left_at),UPDATE(updated_at) ON privchat_group_members TO call_mutator;
GRANT SELECT(group_id,status,all_muted,allow_member_post),UPDATE(updated_at) ON privchat_groups TO call_mutator;
GRANT SELECT(user_id,device_id,session_version,session_state) ON privchat_devices TO call_mutator;
GRANT SELECT(user_id,device_id,session_version) ON privchat_call_push_devices TO call_mutator;
GRANT SELECT(call_id,user_id,device_id,kind,status,call_version),
      INSERT(call_id,user_id,device_id,kind,call_version,expires_at),
      UPDATE(status,last_error,call_version) ON privchat_call_push_outbox TO call_mutator;
GRANT SELECT(call_id,expires_at),DELETE ON privchat_call_peer_events,privchat_call_peer_commands TO call_mutator;
GRANT SELECT(call_id,bucket),DELETE ON privchat_call_peer_rates TO call_mutator;
GRANT SELECT,INSERT ON privchat_call_commands TO call_mutator;
GRANT SELECT(user_id,device_id,command_id) ON privchat_call_peer_commands TO call_mutator;
GRANT SELECT(user_id,blocked_user_id) ON privchat_blacklist TO call_mutator;
"""

CALL_PEER_GRANTS = """
GRANT SELECT(component,revision,settings) ON privchat_component_config TO call_signaller;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO call_signaller;
GRANT UPDATE(revision) ON privchat_service_directory TO call_signaller;
GRANT UPDATE(ready) ON privchat_service_slots TO call_signaller;
GRANT SELECT(call_id,document,state,updated_at),UPDATE(document,state,updated_at) ON privchat_calls TO call_signaller;
GRANT INSERT ON privchat_call_effects TO call_signaller;
GRANT USAGE ON SEQUENCE privchat_call_effects_id_seq,privchat_call_push_outbox_id_seq TO call_signaller;
GRANT SELECT(channel_id,channel_type,direct_user1_id,direct_user2_id,group_id),UPDATE(updated_at) ON privchat_channels TO call_signaller;
GRANT SELECT(group_id,user_id,role,mute_until,permissions,left_at),UPDATE(updated_at) ON privchat_group_members TO call_signaller;
GRANT SELECT(group_id,status,all_muted,allow_member_post),UPDATE(updated_at) ON privchat_groups TO call_signaller;
GRANT SELECT(user_id,device_id,session_version,session_state) ON privchat_devices TO call_signaller;
GRANT SELECT(user_id,device_id,session_version) ON privchat_call_push_devices TO call_signaller;
GRANT SELECT(call_id,user_id,device_id,kind,status,call_version),
      INSERT(call_id,user_id,device_id,kind,call_version,expires_at),
      UPDATE(status,last_error,call_version) ON privchat_call_push_outbox TO call_signaller;
GRANT SELECT(call_id,expires_at),DELETE ON privchat_call_peer_events,privchat_call_peer_commands TO call_signaller;
GRANT SELECT(call_id,bucket),DELETE ON privchat_call_peer_rates TO call_signaller;
GRANT SELECT(user_id,device_id,command_id) ON privchat_call_commands TO call_signaller;
GRANT SELECT,INSERT ON privchat_call_peer_commands,privchat_call_peer_events TO call_signaller;
GRANT SELECT,INSERT,UPDATE(bucket,count) ON privchat_call_peer_rates TO call_signaller;
GRANT SELECT(user_id,blocked_user_id) ON privchat_blacklist TO call_signaller;
"""

RTC_WRITER_GRANTS = """
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO rtc_writer;
GRANT UPDATE(revision) ON privchat_service_directory TO rtc_writer;
GRANT UPDATE(ready) ON privchat_service_slots TO rtc_writer;
GRANT SELECT(component,revision,settings),INSERT(component,revision,settings),UPDATE(revision,settings)
    ON privchat_component_config TO rtc_writer;
GRANT SELECT(call_id,state,document) ON privchat_calls TO rtc_writer;
GRANT SELECT(call_id,kind,completed) ON privchat_call_effects TO rtc_writer;
"""

# State visibility can expire a call and reconcile its notification rows.
CALL_EFFECT_GRANTS = CALL_SWEEP_GRANTS.replace("call_sweeper", "call_effect_writer") + """
GRANT SELECT(id,call_id,kind,payload,completed,next_attempt_at,lease_id,lease_boot),
      UPDATE(completed,next_attempt_at,lease_id,lease_boot) ON privchat_call_effects TO call_effect_writer;
GRANT SELECT(history_message_id),UPDATE(history_message_id) ON privchat_calls TO call_effect_writer;
"""


def verify_call_effects(log):
    roles = re.findall(
        rb"(?m)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+: SELECT id,call_id,kind,payload FROM privchat_call_effects"
        rb"\s+WHERE NOT completed AND next_attempt_at <= [^\n]+ORDER BY id FOR UPDATE SKIP LOCKED LIMIT 1[ \t]*$",
        log.read_bytes())
    if not roles or set(roles) != {b"logic-effects"}:
        raise ValueError("missing or unexpected call effect polling role")


class HistoryHandoff:
    """Lose the first Logic completion after Msg commits a real call summary."""

    def __init__(self, sql):
        self.sql = sql
        self.channel, left, right = map(int, sql("""
            SELECT channel_id,direct_user1_id,direct_user2_id FROM privchat_channels
            WHERE channel_type=0 AND direct_user1_id>0 AND direct_user2_id>0
            ORDER BY message_count DESC,channel_id LIMIT 1""").split("|"))
        sql(f"""
            CREATE SEQUENCE history_attempt;
            GRANT USAGE ON SEQUENCE history_attempt TO call_effect_writer;
            CREATE TABLE history_claims(boot uuid, due bigint, claimed bigint);
            GRANT INSERT ON history_claims TO call_effect_writer;
            CREATE FUNCTION record_history_claim() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO history_claims VALUES(NEW.lease_boot,OLD.next_attempt_at,(extract(epoch from clock_timestamp())*1000)::bigint);
                RETURN NEW;
            END $$;
            CREATE TRIGGER record_history AFTER UPDATE OF lease_id ON privchat_call_effects
                FOR EACH ROW WHEN (NEW.call_id=880077 AND NEW.lease_id IS NOT NULL)
                EXECUTE FUNCTION record_history_claim();
            CREATE FUNCTION fail_history_link() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF nextval('history_attempt')=1 THEN
                    RAISE EXCEPTION 'fixture lost call history completion';
                END IF;
                RETURN NEW;
            END $$;
            CREATE TRIGGER lose_history BEFORE UPDATE OF history_message_id ON privchat_calls
                FOR EACH ROW WHEN (NEW.call_id=880077) EXECUTE FUNCTION fail_history_link();
            INSERT INTO privchat_calls(call_id,channel_id,state,document,updated_at)
            VALUES(880077,{self.channel},'ended','{{
                "channel_type":0,"claims":{{}},"call":{{
                    "call_id":880077,"channel_id":{self.channel},"initiator_id":{left},
                    "media_kind":"audio","state":"ended","version":2,
                    "created_at_ms":1000,"expires_at_ms":46000,"ended_at_ms":2000,
                    "participants":[{{"user_id":{left},"state":"left"}},
                                    {{"user_id":{right},"state":"left"}}]
                }}
            }}',(extract(epoch from clock_timestamp())*1000)::bigint);
            INSERT INTO privchat_call_effects(call_id,version,kind) VALUES(880077,2,'history')""")

    def message(self):
        return self.sql(f"""
            SELECT m.message_id,m.pts FROM privchat_messages m
            JOIN privchat_message_dedup d ON d.message_id=m.message_id
            JOIN privchat_commit_log l ON l.server_msg_id=m.message_id
                AND l.channel_id=m.channel_id AND l.pts=m.pts
            WHERE d.dedup_key='call-summary:880077' AND m.channel_id={self.channel}
              AND m.metadata->>'event'='call.ended' AND m.metadata->>'call_id'='880077'
              AND (SELECT count(*) FROM privchat_messages
                   WHERE metadata->>'call_id'='880077' AND metadata->>'event'='call.ended')=1""")

    def pending(self):
        if self.sql("""SELECT is_called AND last_value=1 AND NOT completed
                AND history_message_id IS NULL AND lease_id IS NOT NULL AND lease_boot IS NOT NULL
                AND next_attempt_at>(extract(epoch from clock_timestamp())*1000)::bigint
            FROM history_attempt,privchat_call_effects JOIN privchat_calls USING(call_id)
            WHERE call_id=880077 AND kind='history'""") != "t":
            return False
        self.original = self.message()
        if not re.fullmatch(r"[1-9]\d*\|[1-9]\d*", self.original):
            raise ValueError("missing or duplicate committed call summary")
        return True

    def completed(self):
        if self.sql("""SELECT completed AND lease_id IS NULL AND lease_boot IS NULL
            FROM privchat_call_effects WHERE call_id=880077 AND kind='history'""") != "t":
            return False
        if self.message() != self.original or self.sql(f"""
            SELECT history_message_id={self.original.split('|')[0]} AND last_value=2
              AND (SELECT count(*)=2 AND count(DISTINCT boot)=2 AND min(due)=0
                   AND max(due)>0 AND bool_and(claimed>=due) FROM history_claims)
            FROM privchat_calls,history_attempt WHERE call_id=880077""") != "t":
            raise ValueError("call summary changed or invalid lease takeover")
        return True

# Dedicated standalone message writer. No directory mutation or account administration.
MESSAGE_COMMIT_GRANTS = """
CREATE ROLE message_writer LOGIN;
GRANT SELECT(user_id,channel_id,is_muted,unread_count) ON privchat_user_channels TO message_writer;
GRANT SELECT(user_id,device_id,device_type) ON privchat_devices TO message_writer;
GRANT SELECT(id,user_id,device_id,platform,vendor,push_token,apns_armed,connected,locale,push_sound,push_revision),
      INSERT(user_id,device_id,platform,vendor,push_token,apns_armed,locale,push_sound,updated_at),
      UPDATE(platform,vendor,push_token,apns_armed,connected,locale,push_sound,push_revision,updated_at),
      DELETE ON privchat_user_devices TO message_writer;
GRANT USAGE ON SEQUENCE privchat_user_devices_id_seq TO message_writer;
GRANT SELECT(user_id,setting_key,value_json,version,updated_at),
      INSERT(user_id,setting_key,value_json,version,updated_at),UPDATE(value_json,version,updated_at)
      ON privchat_user_settings TO message_writer;
GRANT SELECT,INSERT,UPDATE(channel_id,status,followed_at,unfollowed_at,updated_at) ON privchat_bot_follow TO message_writer;
GRANT USAGE ON SEQUENCE privchat_bot_follow_id_seq TO message_writer;
GRANT INSERT(direct_user1_id,direct_user2_id,create_source,create_source_id) ON privchat_channels TO message_writer;
GRANT INSERT(user_id,username,password_hash,phone,email,display_name,avatar_url,user_type,status,privacy_settings,created_at,updated_at,last_active_at,business_system_id,qr_key) ON privchat_users TO message_writer;
GRANT USAGE ON SEQUENCE privchat_users_user_id_seq TO message_writer;
GRANT SELECT(user_id,user_type,status,phone,created_at,last_active_at,business_system_id),UPDATE(username,email,phone,status,last_active_at) ON privchat_users TO message_writer;
GRANT SELECT(username,email,password_hash) ON privchat_users TO message_writer;
GRANT SELECT(display_name,avatar_url,updated_at,sync_version),UPDATE(display_name,avatar_url,updated_at) ON privchat_users TO message_writer;
GRANT SELECT(privacy_settings),UPDATE(privacy_settings) ON privchat_users TO message_writer;
GRANT SELECT(key,value,updated_at),INSERT,UPDATE(value,updated_at) ON privchat_platform_settings TO message_writer;
GRANT SELECT,INSERT,UPDATE,DELETE ON privchat_message_reactions TO message_writer;
GRANT SELECT,INSERT ON privchat_room_policies TO message_writer;
GRANT SELECT,INSERT,UPDATE(revoked_at) ON privchat_room_access_revocations TO message_writer;
GRANT SELECT,INSERT,UPDATE(pinned_by),DELETE ON privchat_group_pinned_messages TO message_writer;
GRANT USAGE ON SEQUENCE privchat_group_pinned_messages_id_seq TO message_writer;
GRANT UPDATE(updated_at,revoked,revoked_at,revoked_by) ON privchat_messages TO message_writer;
GRANT SELECT(channel_id,user_id,last_read_pts) ON privchat_channel_read_cursor TO message_writer;
GRANT SELECT(joined_pts) ON privchat_channel_membership_interval TO message_writer;
GRANT DELETE,UPDATE(created_at) ON privchat_message_dedup TO message_writer;
GRANT SELECT ON privchat_service_directory,privchat_service_slots,privchat_service_registrations TO message_writer;
GRANT UPDATE(revision) ON privchat_service_directory TO message_writer;
GRANT UPDATE(ready) ON privchat_service_slots TO message_writer;
GRANT SELECT(user_id,device_id,session_version,session_state),UPDATE(updated_at) ON privchat_devices TO message_writer;
GRANT SELECT(user_id,user_type,status,display_name,username,qr_key),UPDATE(updated_at,qr_key) ON privchat_users TO message_writer;
GRANT USAGE ON SEQUENCE privchat_channels_channel_id_seq TO message_writer;
GRANT INSERT(group_id,name,description,owner_id,max_members,member_count,created_at,updated_at,qr_key,sync_version) ON privchat_groups TO message_writer;
GRANT INSERT(channel_id,channel_type,group_id,created_at,updated_at,membership_version,sync_version) ON privchat_channels TO message_writer;
GRANT INSERT(sync_version) ON privchat_group_members,privchat_user_channels TO message_writer;
GRANT INSERT(created_at) ON privchat_channel_membership_interval TO message_writer;
GRANT DELETE,UPDATE(membership_version) ON privchat_channels TO message_writer;
GRANT DELETE,UPDATE(owner_id) ON privchat_groups TO message_writer;
GRANT UPDATE(expires_at) ON privchat_group_join_requests TO message_writer;
GRANT UPDATE(left_pts) ON privchat_channel_membership_interval TO message_writer;
GRANT SELECT(sync_version) ON privchat_user_channels TO message_writer;
GRANT SELECT,UPDATE(member_count,updated_at,sync_version,qr_key,name,description) ON privchat_groups TO message_writer;
GRANT SELECT,INSERT(request_id,group_id,user_id,method_type,method_ref,status,message,created_at,updated_at,expires_at),
      UPDATE(status,updated_at,handler_id,reject_reason) ON privchat_group_join_requests TO message_writer;
GRANT INSERT(group_id,user_id,role,joined_at,nickname,left_at,updated_at),
      UPDATE(role,joined_at,left_at,updated_at,mute_until) ON privchat_group_members TO message_writer;
GRANT INSERT(channel_id,user_id,role,joined_at),UPDATE(role,joined_at,left_at)
      ON privchat_channel_participants TO message_writer;
GRANT SELECT(channel_id,user_id,left_pts),INSERT(channel_id,user_id,joined_pts)
      ON privchat_channel_membership_interval TO message_writer;
GRANT SELECT(user_id,channel_id,unread_count,updated_at),UPDATE(unread_count,updated_at),
      INSERT(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
      ON privchat_user_channels TO message_writer;
GRANT USAGE ON SEQUENCE privchat_user_entity_sync_version_seq,privchat_group_sync_version_seq,privchat_group_member_sync_version_seq,
      privchat_channel_membership_interval_id_seq TO message_writer;
GRANT SELECT,UPDATE(server_latest_message_pts,server_latest_message_id,last_message_id,last_message_at,message_count,updated_at)
    ON privchat_channels TO message_writer;
GRANT SELECT ON privchat_group_members,privchat_channel_participants TO message_writer;
GRANT SELECT(file_id,uploader_id,business_type,business_id),UPDATE(business_type,business_id)
    ON privchat_file_uploads TO message_writer;
GRANT SELECT,INSERT,UPDATE ON privchat_channel_pts TO message_writer;
GRANT SELECT,INSERT ON privchat_messages,privchat_message_dedup,privchat_client_msg_registry,privchat_commit_log,
    privchat_message_dispatch_outbox,privchat_message_dispatch_recipient,privchat_message_file_refs TO message_writer;
GRANT USAGE ON SEQUENCE privchat_channel_entity_sync_version_seq,privchat_commit_log_id_seq TO message_writer;
GRANT SELECT,INSERT,UPDATE(notify_batch,notify_owner,notify_due,notify_attempts,notify_sent)
    ON privchat_message_delivery_receipts TO message_writer;
GRANT SELECT,INSERT,UPDATE(notified_sessions) ON privchat_timeline_recovery_audit TO message_writer;
GRANT UPDATE(state,last_error,next_attempt_at,lease_owner,lease_until,attempts,lease_token)
    ON privchat_message_dispatch_recipient TO message_writer;
GRANT DELETE,UPDATE(status,dispatched_at) ON privchat_message_dispatch_outbox TO message_writer;
CREATE FUNCTION require_message_writer() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF current_user <> 'message_writer' OR current_setting('application_name') <> 'logic-messages' THEN
        RAISE EXCEPTION 'unexpected message writer';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER require_dispatch_claim BEFORE UPDATE OF attempts ON privchat_message_dispatch_recipient
    FOR EACH ROW WHEN (NEW.attempts > OLD.attempts) EXECUTE FUNCTION require_message_writer();
CREATE TRIGGER require_dispatch_writer BEFORE UPDATE OF state ON privchat_message_dispatch_recipient
    FOR EACH ROW WHEN (NEW.state IN (1,2)) EXECUTE FUNCTION require_message_writer();
CREATE TRIGGER require_receipt_writer BEFORE INSERT OR UPDATE OF notify_batch ON privchat_message_delivery_receipts
    FOR EACH ROW EXECUTE FUNCTION require_message_writer();
CREATE TRIGGER require_message_writer BEFORE INSERT ON privchat_client_msg_registry
    FOR EACH ROW EXECUTE FUNCTION require_message_writer();
"""


def verify_msg_writer_session(sql, previous=None, *, voter=None):
    """Exactly one restricted Msg backend must own the process-wide lock."""
    key = 0x5052495643484154  # SINGLE_INSTANCE_ADVISORY_LOCK_KEY
    rows = sql(f"""SELECT a.application_name, a.pid, a.backend_start, EXISTS (
        SELECT FROM pg_locks l WHERE l.pid=a.pid AND l.database=a.datid
          AND l.locktype='advisory' AND l.granted AND l.mode='ExclusiveLock'
          AND l.objsubid=1 AND l.classid::bigint={key >> 32}
          AND l.objid::bigint={key & 0xffffffff})
        FROM pg_stat_activity a JOIN pg_roles r ON r.rolname=a.usename
        WHERE a.usename='msg_guard' AND NOT r.rolsuper AND r.rolconnlimit=1""").splitlines()
    if len(rows) != 1 or not rows[0].endswith("|t"):
        raise RuntimeError("expected one restricted Msg connection holding the writer lock")
    if voter is not None and rows[0].partition("|")[0] != f"msg-voter-{voter}":
        raise RuntimeError("writer lock does not belong to the elected Msg voter")
    if previous is not None and rows[0] != previous:
        raise RuntimeError("Msg writer session changed during split verification")
    return rows[0]


def verify_cursor_writer(log, offset):
    with log.open("rb") as stream:
        stream.seek(offset)
        data = stream.read()
    writers = re.findall(
        rb"(?mi)^([^ \t\n]*)[ \t]+LOG:[ \t]+execute [^:\n]+:\s+"
        rb"INSERT INTO (?:public\.)?privchat_channel_read_cursor\b", data)
    if set(writers) != {b"logic-channels"}:
        raise ValueError("missing or unexpected read cursor writer")
