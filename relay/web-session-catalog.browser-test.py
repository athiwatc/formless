"""Exercise bounded sidebar, switcher and link lookups with an in-memory catalog."""
import functools
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_fixture import chromium_executable


class QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


HOOK = r"""
  window.setupCatalog = async () => {
    $("pair").classList.add("hidden");
    $("app").classList.remove("hidden");
    S.storageScope = "catalog-fixture";
    S.local = S.daemonOnline = true;
    S.view = "chat";
    S.channel = {};
    const rows = Array.from({length: 10000}, (_, i) => ({
      id: "a" + i.toString(16).padStart(7, "0") + "-0123-4567-89ab-cdef01234567",
      name: "Session " + i, updated_at: "2026-12-01T00:00:00Z",
    }));
    const calls = window.catalogCalls = [];
    request = async r => {
      if (r.type === "session_usage") return {runs: 0, total: {steps: 0}};
      if (r.type === "add_job") throw new Error("paging must not submit a job");
      if (r.type === "get_session_page") return {
        session: rows.find(s => s.id === r.id), history_revision: 0, history_has_older: false,
        messages: [{id: r.id + "-msg", seq: 3, role: "assistant", content: "Linked response"}],
      };
      if (r.type !== "list_sessions_page") return {};
      calls.push(r);
      const q = (r.query || "").toLowerCase();
      const matches = rows.filter(s => s.id.startsWith(q) || s.name.toLowerCase().includes(q));
      const offset = Number(r.cursor || 0), end = offset + r.limit;
      return {sessions: matches.slice(offset, end), total: matches.length,
              next_cursor: end < matches.length ? String(end) : null};
    };
    act = async r => {
      if (r.type === "create_session") calls.push(r);
      return null;
    };
    window.catalogState = () => [S.sessions.length, S.catalog.cursor, S.current];
    window.switchSession = openSwitcher;
    window.openFirst = async () => {
      await openSession(rows[0].id);
      await refreshSessions();
      return [rows[0].id, rows[75].id];
    };
    window.openJob = () => { void newJob(); };
    window.addNameCollision = () => { rows[0].name = rows[9998].id; };
    await refreshSessions();
    return [rows[9998].id, rows[9999].id];
  };
"""


def run():
    root = Path(__file__).resolve().parent / "web"
    source = (root / "app.js").read_text()
    end = source.rindex("\n})();")
    handler = functools.partial(QuietHandler, directory=str(root))
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=chromium_executable(p))
            page = browser.new_page(viewport={"width": 1280, "height": 900}, service_workers="block")
            errors = []
            page.on("pageerror", lambda error: errors.append(str(error)))
            page.route("**/app.js*", lambda route: route.fulfill(
                body=source[:end] + HOOK + source[end:], content_type="text/javascript"))
            page.goto(f"http://127.0.0.1:{server.server_port}/")
            page.set_default_timeout(5000)
            target, linked = page.evaluate("setupCatalog()")
            assert page.evaluate("catalogState().slice(0, 2)") == [50, "50"]
            page.get_by_role("button", name="Load more Sessions").click()
            expect(page.locator("#sessions > [data-session-id]")).to_have_count(100)
            page.evaluate("switchSession()")
            query = page.get_by_role("textbox", name="Find a Session")
            prefix = target[:8].upper()
            query.fill(prefix)
            query.press("ArrowDown")  # An empty, pending result set has no previous row.
            page.wait_for_function("catalogCalls.length === 3")
            selected = page.locator('.switcher [role=option][aria-selected="true"]')
            expect(selected).to_contain_text("Session 9998")
            expect(selected).to_contain_text(target)
            query.press("Enter")
            page.wait_for_function("id => catalogState()[2] === id", arg=target)
            assert page.evaluate("catalogState()") == [101, "100", target]
            page.evaluate("id => location.hash = 's=' + id + '&m=3&i=' + id + '-msg'", linked)
            page.wait_for_function("id => catalogState()[2] === id", arg=linked)
            expect(page.locator(".message-target")).to_have_attribute("data-message-id", linked + "-msg")
            assert page.evaluate("catalogState()") == [102, "100", linked]
            calls = page.evaluate("catalogCalls")
            assert [call.get("query") for call in calls] == [None, None, prefix, linked], calls
            assert all(call["type"] == "list_sessions_page" and call["limit"] == 50
                       for call in calls), calls
            # A pasted full ID must beat an unrelated Session named after that ID.
            page.evaluate("addNameCollision(); switchSession()")
            query.fill(target)
            page.wait_for_function("catalogCalls.length === 5")
            expect(page.locator(".switcher [role=option]").first).to_contain_text("Session 9998")
            query.press("Enter")
            page.wait_for_function("id => catalogState()[2] === id", arg=target)
            # Refresh evicts the old target. History should resolve it, not
            # mistake the new partial list for a deletion.
            first, older = page.evaluate("openFirst()")
            assert page.evaluate("catalogState()") == [50, "50", first]
            page.go_back()
            page.wait_for_function("id => catalogState()[2] === id", arg=target)
            page.go_forward()
            page.wait_for_function("id => catalogState()[2] === id", arg=first)
            page.evaluate("openJob()")
            dialog = page.get_by_role("dialog", name="New job")
            picker = dialog.get_by_role("combobox", name="Session", exact=True)
            picker.select_option(value=first)
            dialog.get_by_role("button", name="Load more Sessions").click()
            expect(picker.get_by_role("option", name="Session 75", exact=True)).to_have_count(1)
            expect(picker).to_have_value(first)
            picker.select_option(value=older)
            expect(picker).to_have_value(older)
            dialog.get_by_role("button", name="Cancel").click()
            assert not errors, errors
            print("PASS 10,000 Sessions: two pages and off-page prefix/link in four calls, exact ID priority, Back/Forward, New job paging")
            browser.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    run()
