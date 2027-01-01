"""Validate planned listeners for one split-server network namespace before startup."""
import argparse
from contextlib import ExitStack
from ipaddress import ip_address
import json
from pathlib import Path
import socket
import sys

try:
    import tomllib
except ImportError:
    try:
        import tomli as tomllib
    except ImportError:
        # Older macOS toolchains can ship only pip's vendored TOML parser.
        from pip._vendor import tomli as tomllib

RANGES = {"gate": (9001, 9099), "logic": (9101, 9199), "msg": (9201, 9299),
          "file": (9801, 9899), "api": (9090, 9090)}
RESERVED = {9080: "gate.ws", 9083: "legacy.file", 9090: "api", 9880: "file.http"}


def endpoint(text):
    host, sep, value = text.rpartition(":")
    if not sep or not value.isascii() or not value.isdecimal():
        raise ValueError("expected IP:port")
    if host.startswith("[") and host.endswith("]"):
        ip = ip_address(host[1:-1])
        if ip.version != 6 or ip.ipv4_mapped is not None:
            raise ValueError("expected native IPv6 address")
    else:
        if ":" in host:
            raise ValueError("IPv6 requires brackets")
        ip = ip_address(host)
    return ip, int(value)


def listeners(args):
    for path in args.gate:
        gate = tomllib.loads(path.read_text())
        for name in ("tcp", "quic", "ws"):
            yield "gate." + name, gate[name]
    for path in args.logic:
        logic = json.loads(path.read_text())
        yield "logic.directory", logic["bind"]
        if logic.get("projection_bind") is not None:
            yield "logic.projection", logic["projection_bind"]
    for address in args.msg:
        yield "msg.msg", address
    for path, address in args.voter:
        config = tomllib.loads(Path(path).read_text())
        local = [p for p in config["peers"] if p["id"] == config["node_id"]]
        if len(local) != 1 or local[0]["msg"] != address:
            raise ValueError("local voter must match PRIVCHAT_MSG_BIND exactly")
        peer = local[0]
        yield "msg.msg", address
        yield "msg.addr", peer["addr"]
        if peer.get("routed") or peer.get("ingress") is not None:
            yield "msg.ingress", peer["ingress"]
    for path in args.file:
        config = json.loads(path.read_text())
        yield "file.http", config["bind"]
        if config.get("control") is not None:
            yield "file.control", config["control"]["bind"]
    for address in args.api:
        yield "api", address
    for address in args.file_proxy:
        yield "file.proxy", address


def validate(entries):
    plan = []
    for label, address in entries:
        ip, port = endpoint(address)
        kind = "udp" if label == "gate.quic" else "tcp"
        low, high = RANGES[label.split(".")[0]]
        owner = "file.http" if label == "file.proxy" else label
        if not low <= port <= high or RESERVED.get(port, owner) != owner:
            raise ValueError(f"{label} cannot use port {port}")
        if label == "file.http" and not ip.is_loopback:
            raise ValueError("File HTTP backend requires loopback")
        if label.startswith("msg.") and ip.is_unspecified:
            raise ValueError("Msg requires a concrete IP")
        for other, host, number, protocol in plan:
            if (number, protocol) != (port, kind):
                continue
            # Conservatively treat [::] as dual-stack across platforms.
            if (ip == host or (ip.version == host.version and (ip.is_unspecified or host.is_unspecified))
                    or str(host) == "::" or str(ip) == "::"):
                raise ValueError(f"{label} conflicts with {other} on {kind}/{port}")
        plan.append((label, ip, port, kind))
    if not plan:
        raise ValueError("no listeners supplied")
    return plan


def probe(plan):
    with ExitStack() as sockets:
        for label, ip, port, kind in plan:
            family = socket.AF_INET6 if ip.version == 6 else socket.AF_INET
            sock = sockets.enter_context(socket.socket(
                family, socket.SOCK_DGRAM if kind == "udp" else socket.SOCK_STREAM))
            try:
                sock.bind((str(ip), port))
            except OSError as exc:
                raise ValueError(f"{label} cannot bind {kind}/{port}: {exc.strerror}") from exc


def parser():
    cli = argparse.ArgumentParser(description=__doc__)
    for role in ("gate", "logic", "file"):
        cli.add_argument("--" + role, type=Path, action="append", default=[])
    for name in ("msg", "api", "file-proxy"):
        cli.add_argument("--" + name, metavar="IP:PORT", action="append", default=[])
    cli.add_argument("--voter", nargs=2, metavar=("RAFT_TOML", "PRIVCHAT_MSG_BIND"),
                     action="append", default=[])
    cli.add_argument("--probe", action="store_true", help="temporarily bind every local socket")
    return cli


def main():
    args = parser().parse_args()
    try:
        plan = validate(listeners(args))
        if args.probe:
            probe(plan)
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        # Do not echo config contents or credentials on parse failures.
        print(f"split port check failed: {exc if type(exc) is ValueError else type(exc).__name__}",
              file=sys.stderr)
        return 1
    print(f"validated {len(plan)} split listeners" + (" and checked local binds" if args.probe else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
