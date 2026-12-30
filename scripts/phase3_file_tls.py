"""Loopback-only HTTPS origins for the private File download fixture."""
import http.client
import http.server
import json
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import threading


class Download(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        # Signed query strings must never appear in fixture logs.
        pass

    def do_HEAD(self):
        self.forward()

    def do_GET(self):
        self.forward()

    def forward(self):
        host = f"{self.server.origin}:{self.server.server_port}"
        if self.headers.get("Host") != host or not self.path.startswith("/files/"):
            self.send_error(404)
            return
        upstream = http.client.HTTPConnection("127.0.0.1", self.server.backend, timeout=5)
        try:
            headers = {"Range": self.headers["Range"]} if "Range" in self.headers else {}
            upstream.request(self.command, self.path, headers=headers)
            response = upstream.getresponse()
            self.send_response(response.status)
            for name in ("Content-Type", "Content-Length", "Content-Range", "Accept-Ranges",
                         "Cache-Control", "X-Content-Type-Options"):
                value = response.getheader(name)
                if value is not None:
                    self.send_header(name, value)
            self.end_headers()
            if self.command != "HEAD":
                shutil.copyfileobj(response, self.wfile)
        finally:
            upstream.close()


class Origin(http.server.ThreadingHTTPServer):
    def get_request(self):
        sock, addr = super().get_request()
        sock.settimeout(5)
        return self.context.wrap_socket(sock, server_side=True), addr

    def handle_error(self, request, client_address):
        # Suppress request paths and surface unexpected failures to the driver.
        raise RuntimeError("File fixture TLS forwarding failed") from None


def serve(host, port, serial):
    key, cert = host + ".key", host + ".pem"
    Path("origin.ext").write_text(f"subjectAltName=DNS:{host}\nbasicConstraints=CA:FALSE\n"
                                  "extendedKeyUsage=serverAuth\n")
    for args in [
        ["req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=" + host,
         "-keyout", key, "-out", "origin.csr"],
        ["x509", "-req", "-in", "origin.csr", "-CA", "directory-ca.pem", "-CAkey", "ca.key",
         "-set_serial", str(serial), "-days", "2", "-extfile", "origin.ext", "-out", cert],
    ]:
        subprocess.run(["openssl", *args], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    Path(key).chmod(0o600)
    server = Origin(("127.0.0.1", 0), Download)
    server.origin, server.backend = host, port
    server.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    server.context.load_cert_chain(cert, key)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    client = ssl.create_default_context(cafile="directory-ca.pem")
    with socket.create_connection(server.server_address, timeout=5) as sock:
        with client.wrap_socket(sock, server_hostname=host):
            pass
    try:
        with socket.create_connection(server.server_address, timeout=5) as sock:
            client.wrap_socket(sock, server_hostname="wrong.invalid").close()
    except ssl.SSLCertVerificationError:
        pass
    else:
        raise RuntimeError("invalid File hostname accepted")
    return server.server_port


if __name__ == "__main__":
    ports = json.loads(Path("file-ports.json").read_text())
    assert len(ports) == 2
    bound = [serve(name + ".invalid", ports[i], 10001 + i) for i, name in enumerate(("one", "two"))]
    ready = Path("tls-ports.tmp")
    ready.write_text(json.dumps(bound))
    ready.replace("tls-ports.json")
    threading.Event().wait()
