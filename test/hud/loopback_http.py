"""HTTPServer for the tests' loopback servers, minus the reverse DNS lookup.

http.server.HTTPServer.server_bind calls socket.getfqdn(host), i.e. gethostbyaddr('127.0.0.1'), which took 35 s per
server on a worker Mac; the tests never read server_name.
"""

import socketserver
from http.server import HTTPServer


class LoopbackHTTPServer(HTTPServer):
    def server_bind(self) -> None:
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]
