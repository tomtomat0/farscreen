"""Serves packages the way GitHub serves a release, for distro.sh.

    stand-in.py <folder with the packages> <certificate> <key> <port>
"""

import http.server
import pathlib
import ssl
import sys

folder, certificate, key, port = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3], int(sys.argv[4])


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        # /releases/latest/download/<file> and /releases/download/v<version>/<file>
        parts = self.path.strip("/").split("/")
        file = folder / parts[-1]
        if len(parts) != 4 or parts[0] != "releases" or "download" not in parts or not file.is_file():
            self.send_error(404)
            return
        data = file.read_bytes()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(certificate, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
