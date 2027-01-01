from ipaddress import ip_address
import json
from check_split_ports import tomllib
from urllib.parse import urlsplit
from pathlib import Path
import socket
from tempfile import TemporaryDirectory
import unittest

from check_split_ports import listeners, parser, probe, validate


class SplitPorts(unittest.TestCase):
    def test_gate_example_and_msg_seed(self):
        gate = Path(__file__).resolve().parents[1] / "gate.example.toml"
        self.assertIn('seeds = ["127.0.0.1:9201"]', gate.read_text())
        args = parser().parse_args(["--gate", str(gate), "--msg", "127.0.0.1:9201"])
        self.assertEqual([p[2:] for p in validate(listeners(args))],
                         [(9001, "tcp"), (9001, "udp"), (9080, "tcp"), (9201, "tcp")])

    def test_file_defaults_match_advertised_url(self):
        for name in ("config.toml", "config.example.toml"):
            config = tomllib.loads((Path(__file__).resolve().parents[1] / name).read_text())
            self.assertEqual(config["file"]["server_port"], 9880)
            self.assertEqual(urlsplit(config["file"]["server_api_base_url"]).port, 9880)

    def test_gate_can_use_unreserved_ports(self):
        for port in (9081, 9083, 9099):
            validate([("gate.tcp", f"127.0.0.1:{port}")])

    def test_reserved_ports_and_wrong_ranges(self):
        for label, port in (("gate.tcp", 9080), ("gate.quic", 9090),
                            ("file.control", 9880), ("logic.directory", 9100),
                            ("msg.addr", 9300), ("api", 9091), ("file.http", 9900)):
            with self.subTest(label=label), self.assertRaises(ValueError):
                validate([(label, f"127.0.0.1:{port}")])
        with self.assertRaises(ValueError):
            validate([("file.http", "0.0.0.0:9880")])
        with self.assertRaises(ValueError):
            validate([])

    def test_wildcard_and_dual_stack(self):
        for host in ("0.0.0.0", "[::]", "127.0.0.1"):
            with self.assertRaises(ValueError):
                validate([("gate.tcp", f"{host}:9001"), ("gate.tcp", "127.0.0.1:9001")])
        self.assertEqual(len(validate([("gate.tcp", "127.0.0.2:9001"),
                                       ("gate.tcp", "127.0.0.1:9001")])), 2)

    def test_local_voter_and_separate_control_planes(self):
        with TemporaryDirectory() as root:
            def write(name, data):
                path = Path(root) / name
                path.write_text(data)
                return str(path)
            raft = write("raft.toml", 'node_id=1\n[[peers]]\nid=1\nmsg="127.0.0.1:9201"\n'
                         'addr="127.0.0.1:9231"\nrouted=true\ningress="127.0.0.1:9261"\n'
                         '[[peers]]\nid=2\nmsg="10.1.1.2:9201"\naddr="10.1.1.2:9231"')
            logic = write("logic.json", json.dumps(dict(bind="127.0.0.1:9101",
                                                       projection_bind="127.0.0.1:9151")))
            file = write("file.json", json.dumps(dict(bind="127.0.0.1:9881",
                                                     control=dict(bind="127.0.0.1:9801"))))
            args = parser().parse_args(["--logic", logic, "--file", file, "--voter", raft,
                                        "127.0.0.1:9201", "--file-proxy", "127.0.0.1:9880",
                                        "--api", "127.0.0.1:9090"])
            self.assertEqual(len(validate(listeners(args))), 9)
            args.voter[0][1] = "127.0.0.1:9202"
            with self.assertRaises(ValueError):
                validate(listeners(args))

    def test_probe_occupied_udp_and_release(self):
        with socket.socket(type=socket.SOCK_DGRAM) as busy:
            busy.bind(("127.0.0.1", 0))
            port = busy.getsockname()[1]
            plan = [("gate.quic", ip_address("127.0.0.1"), port, "udp")]
            with self.assertRaises(ValueError):
                probe(plan)
        probe(plan)
        probe(plan)
