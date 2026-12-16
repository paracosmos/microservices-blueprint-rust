"""Answers Let's Encrypt HTTP-01 challenges for one ACME account.

Usage: acme-responder.py <address> <port> <account key thumbprint>

The answer is "<token>.<thumbprint>" (RFC 8555, section 8.3), so it needs no
list of tokens and no secret. Anything else gets 404.
"""

import re
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHALLENGE = re.compile(r"/\.well-known/acme-challenge/([A-Za-z0-9_-]{1,128})")


class Responder(BaseHTTPRequestHandler):
    timeout = 10
    thumbprint = ""

    def do_GET(self):
        match = CHALLENGE.fullmatch(self.path)
        body = f"{match[1]}.{self.thumbprint}".encode() if match else b""
        self.send_response(200 if match else 404)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    address, port, Responder.thumbprint = sys.argv[1:]
    ThreadingHTTPServer((address, int(port)), Responder).serve_forever()
