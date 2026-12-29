"""CI-only CPU broker fixture; media processing still runs in the real handlers."""
import json
import os
from threading import Lock
from urllib.parse import parse_qs, urlsplit
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class BrokerServer(ThreadingHTTPServer):
    def __init__(self, address):
        super().__init__(address, BrokerHandler)
        self.leases = {}
        self.lease_lock = Lock()
        self.cores = sorted(os.sched_getaffinity(0))


class BrokerHandler(BaseHTTPRequestHandler):
    def reply(self, status, payload):
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path == "/cpu/user_cores":
            user_id = parse_qs(url.query).get("user_id", ["0"])[0]
            with self.server.lease_lock:
                busy = user_id in self.server.leases.values()
            self.reply(200, {"is_busy": busy})
        else:
            self.reply(404, {})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
        if self.path == "/cpu/acquire":
            user_id = parse_qs(body).get("user_id", ["0"])[0]
            with self.server.lease_lock:
                core = next((c for c in self.server.cores if c not in self.server.leases), None)
                if core is not None:
                    self.server.leases[core] = user_id
            self.reply(200, {"cores": [] if core is None else [core]})
        elif self.path == "/cpu/release":
            with self.server.lease_lock:
                for core in json.loads(body).get("cores", []):
                    self.server.leases.pop(core, None)
            self.reply(200, {"ok": True})
        else:
            self.reply(404, {})


if __name__ == "__main__":
    BrokerServer(("127.0.0.1", 6589)).serve_forever()
