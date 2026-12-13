"""Loopback-only fixture for the pinned CLI. No provider credentials or external calls."""

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import sys


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if (self.path != "/v1/chat/completions"
                or self.headers.get("Authorization") != "Bearer local-fixture-only-700"
                or request.get("model") != "fixture"
                or "fixture greeting" not in json.dumps(request.get("messages"))):
            self.send_error(400)
            return
        usage = dict(prompt_tokens=10, completion_tokens=3, total_tokens=13)
        if request.get("stream"):
            chunks = [
                dict(model="fixture", choices=[dict(index=0, delta={"content": "Fixture hello"}, finish_reason=None)]),
                dict(model="fixture", choices=[dict(index=0, delta={}, finish_reason="stop")], usage=usage),
            ]
            data = "".join("data: " + json.dumps(chunk) + "\n\n" for chunk in chunks) + "data: [DONE]\n\n"
            content_type = "text/event-stream"
        else:
            message = dict(role="assistant", content="Fixture hello")
            data = json.dumps(dict(model="fixture", choices=[dict(index=0, message=message, finish_reason="stop")],
                                   usage=usage))
            content_type = "application/json"
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data.encode())))
        self.end_headers()
        self.wfile.write(data.encode())


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        Path(sys.argv[1]).write_text(f"http://127.0.0.1:{server.server_port}/v1", encoding="utf-8")
        server.serve_forever()
