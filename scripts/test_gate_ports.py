"""Test the actual port selector without starting the top-level cluster fixture."""
import ast
from pathlib import Path
import socket
import unittest
from unittest.mock import patch


class PortSelection(unittest.TestCase):
    def test_skip_udp_conflict_and_duplicate(self):
        path = Path(__file__).with_name("gate_msg_e2e.py")
        tree = ast.parse(path.read_text())
        node, = [n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "port"]
        host = "127.0.0.1"
        env = dict(host=host, ports=set(), socket=socket)
        exec(compile(ast.Module(body=[node], type_ignores=[]), str(path), "exec"), env)
        original = socket.socket
        with original() as tcp, original(type=socket.SOCK_DGRAM) as occupied:
            tcp.bind((host, 0))
            busy = tcp.getsockname()[1]
            occupied.bind((host, busy))
            # Feed a real TCP socket with an already occupied UDP counterpart.
            class Candidate(original):
                def bind(self, address):
                    if self.type == socket.SOCK_STREAM and not getattr(Candidate, "first", False):
                        Candidate.first = True
                        tcp.close()
                        return super().bind((host, busy))
                    return super().bind(address)
            with patch.object(socket, "socket", Candidate):
                chosen = env["port"]()
                self.assertNotEqual(chosen, busy)
                self.assertNotEqual(chosen, env["port"]())
            with original() as t, original(type=socket.SOCK_DGRAM) as u:
                t.bind((host, chosen))
                u.bind((host, chosen))


if __name__ == "__main__":
    unittest.main()
