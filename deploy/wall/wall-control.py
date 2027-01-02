#!/usr/bin/env python3
"""The wall's control endpoint: read or replace the URL the panel shows."""
import http.server
import os
import socketserver
import subprocess
import sys
import urllib.parse

URL_FILE = "/tmp/wall/url"
PORT = int(os.environ.get("WALL_CONTROL_PORT", "8080"))


def current() -> str:
    try:
        with open(URL_FILE) as file:
            return file.read().strip()
    except OSError:
        return ""


def restart_browser() -> None:
    # The loop in wall-browser-loop.sh brings chromium back with whatever
    # URL_FILE holds; killing it is the whole "navigate" operation.
    # /usr/bin/chromium is a wrapper that execs the real binary, so the
    # pattern has to name the binary the process ends up as.
    subprocess.run(["pkill", "-f", "^/usr/lib/chromium/chromium"], check=False)


class Handler(http.server.BaseHTTPRequestHandler):
    def reply(self, code: int, body: str) -> None:
        data = (body + "\n").encode()
        self.send_response(code)
        self.send_header("content-type", "text/plain; charset=utf-8")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        if urllib.parse.urlparse(self.path).path in ("/", "/url"):
            self.reply(200, current())
        else:
            self.reply(404, "not found")

    def do_POST(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        query = urllib.parse.parse_qs(parsed.query)
        if parsed.path == "/nav":
            url = (query.get("url") or [""])[0]
            if not url.startswith(("http://", "https://")):
                self.reply(400, "url must be http:// or https://")
                return
            with open(URL_FILE, "w") as file:
                file.write(url)
            restart_browser()
            self.reply(200, url)
        elif parsed.path == "/reload":
            restart_browser()
            self.reply(200, current())
        else:
            self.reply(404, "not found")

    def log_message(self, fmt: str, *args) -> None:
        sys.stderr.write("control: " + fmt % args + "\n")


socketserver.TCPServer.allow_reuse_address = True
with socketserver.TCPServer(("0.0.0.0", PORT), Handler) as server:
    print(f"wall-control listening on 0.0.0.0:{PORT}", flush=True)
    server.serve_forever()
