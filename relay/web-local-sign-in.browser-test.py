#!/usr/bin/env python3
"""Drive local sign-in across loopback origins with inert markers, no daemon."""
import base64
from contextlib import ExitStack, contextmanager
import hashlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_fixture import browser_engines, chromium_executable

WEB = Path(__file__).resolve().parent / "web"
INDEX = (WEB / "index.html").read_bytes().replace(
    b"<head>", b'<head><meta name="formless-local" content="1">', 1
)
PROTOCOL = "formless-local-v1"
WEBSOCKET_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class LoopbackFixture(SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def __init__(self, *args):
        super().__init__(*args, directory=WEB)

    def log_message(self, *_):
        pass

    def reply(self, status, body=b"", content_type="text/plain"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Referrer-Policy", "no-referrer")
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != "/auth" or self.server.marker is None:
            return self.reply(404)
        if self.headers.get("Origin") != self.server.origin:
            return self.reply(403)
        if self.rfile.read(int(self.headers.get("Content-Length", "0"))) != self.server.link:
            return self.reply(401)
        self.server.auth_count += 1
        self.reply(200, self.server.marker.encode())

    def do_GET(self):
        if self.server.marker is None:
            # Check presence only; never read or record header values.
            clean = self.path == "/probe" and not any(
                name in self.headers for name in ("Cookie", "Authorization", "Sec-WebSocket-Protocol")
            )
            return self.reply(200 if clean else 400)
        if self.path == "/":
            return self.reply(200, INDEX, "text/html")
        if self.path == "/ws":
            return self.upgrade()
        super().do_GET()

    def upgrade(self):
        if (
            self.headers.get("Origin") != self.server.origin
            or self.headers.get("Sec-WebSocket-Protocol") != f"{PROTOCOL}, auth.{self.server.marker}"
        ):
            return self.reply(403)
        key = self.headers["Sec-WebSocket-Key"]
        accept = base64.b64encode(hashlib.sha1((key + WEBSOCKET_GUID).encode()).digest())
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept.decode())
        self.send_header("Sec-WebSocket-Protocol", PROTOCOL)
        self.end_headers()
        self.close_connection = True
        self.connection.settimeout(30)
        try:
            while self.rfile.read1(4096):
                pass
        except (TimeoutError, ConnectionError):
            pass


@contextmanager
def loopback(marker=None):
    with ThreadingHTTPServer(("127.0.0.1", 0), LoopbackFixture) as server:
        server.origin = f"http://127.0.0.1:{server.server_port}"
        server.link = f"fixture-link-{marker or ''}".encode()
        server.marker = marker * 64 if marker else None
        server.auth_count = 0
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join(timeout=5)


def check(browser):
    with ExitStack() as stack:
        first = stack.enter_context(loopback("a"))
        second = stack.enter_context(loopback("b"))
        observer = stack.enter_context(loopback())
        context = browser.new_context(service_workers="block")
        stack.callback(context.close)
        a, b = context.new_page(), context.new_page()
        for page, server in [(a, first), (b, second)]:
            page.goto(f"{server.origin}/#local={server.link.decode()}")
            expect(page.locator("#conn")).to_have_text("● connected")
            assert page.url == f"{server.origin}/", "login fragment must be removed"

        # Reload the first after signing in to the second in the same profile.
        a.reload()
        expect(a.locator("#conn")).to_have_text("● connected")
        expect(b.locator("#conn")).to_have_text("● connected")
        assert first.auth_count == second.auth_count == 1, "reconnect must not spend another link"
        probe = context.new_page().goto(f"{observer.origin}/probe")
        assert probe.status == 200, "unrelated port must receive no ambient authentication headers"

        a.locator("#disconnect").click()
        expect(a.locator("#pair-error")).to_contain_text("Not signed in")
        expect(a.locator("#pair")).to_be_visible()
        b.reload()
        expect(b.locator("#conn")).to_have_text("● connected")
        assert first.auth_count == second.auth_count == 1


if __name__ == "__main__":
    with sync_playwright() as playwright:
        for engine in browser_engines():
            launcher = getattr(playwright, engine)
            options = {"executable_path": chromium_executable(playwright)} if engine == "chromium" else {}
            browser = launcher.launch(**options)
            try:
                check(browser)
                print(f"PASS {engine}: isolated local sign-in, reload, and disconnect", flush=True)
            finally:
                browser.close()
