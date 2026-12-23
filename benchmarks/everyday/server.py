"""Serves site.html and writes what a page submits to the file given as argument."""
import http.server
import sys
from pathlib import Path

HTML = (Path(__file__).parent / (sys.argv[2] if len(sys.argv) > 2 else "site.html")).read_bytes()


class Site(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(HTML)

    def do_POST(self):
        Path(sys.argv[1]).write_bytes(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(204)
        self.end_headers()

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", 8080), Site).serve_forever()
