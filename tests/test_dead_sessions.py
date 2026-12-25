"""A connection that died without a goodbye must not keep its owner out."""
import base64
import importlib.util
import socket
import unittest
from pathlib import Path
from unittest import mock

spec = importlib.util.spec_from_file_location("wire_server_dead_sessions", Path(__file__).parents[1] / "wire-server.py")
server = importlib.util.module_from_spec(spec)
spec.loader.exec_module(server)


class DeadSessionTests(unittest.TestCase):
    def test_a_refused_sign_in_makes_the_server_try_the_old_connection(self):
        old, new = mock.Mock(), mock.Mock()
        public = base64.b64encode(b"p" * 32).decode()
        hello = {"type": "hello", "version": "1.6.0", "name": "ann"}
        sent = []
        with mock.patch.object(server, "receive", return_value=hello), \
             mock.patch.object(server, "valid_hello", return_value=("ann", public, public)), \
             mock.patch.object(server, "load_users", return_value={}), \
             mock.patch.object(server, "send", lambda sock, packet: sent.append((sock, packet))), \
             mock.patch.dict(server.ONLINE, {"ann": ("ann", old, public, "", public)}, clear=True):
            server.handle(new, ("127.0.0.1", 1))
            self.assertIs(server.ONLINE["ann"][1], old)  # a living connection keeps its place
        self.assertEqual(sent, [(old, {"type": "pong"}), (new, {"type": "error", "message": "username is already online"})])

    def test_connections_are_watched(self):
        with socket.socket() as sock:
            server.notice_dead_connections(sock)
            self.assertTrue(sock.getsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE))
            if hasattr(socket, "TCP_USER_TIMEOUT"):
                self.assertEqual(sock.getsockopt(socket.IPPROTO_TCP, socket.TCP_USER_TIMEOUT), 20_000)


if __name__ == "__main__":
    unittest.main()
