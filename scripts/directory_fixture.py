"""Short-lived mTLS identities for the local Raft migration test."""
import hashlib
import json
import ssl
import subprocess


def configure(tmp, bind, voters, gates):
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
    (tmp / "logic.json").write_text(json.dumps(server))
    return clients
