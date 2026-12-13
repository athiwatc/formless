#!/usr/bin/env python3
"""Focused browser regression for off-page edit and topic requests."""
import functools
import http.server
from pathlib import Path
import threading

from playwright.sync_api import expect, sync_playwright

from browser_fixture import chromium_executable

ROOT = Path(__file__).resolve().parent
HOOK = r"""
  const F = window.__offpageActions = { calls: [], pages: [], proposals: [] };
  request = async req => {
    F.calls.push(structuredClone(req));
    if (req.type === "get_session_page") return F.pages.shift() || {
      session: S.sessions.find(session => session.id === req.id), messages: [],
      history_has_older: false, history_revision: S.historyRevision,
    };
    if (req.type === "propose_topic") {
      F.proposals.push(structuredClone(req));
      return { id: "offpage-topic", name: req.proposal.name, workspace: null, workspace_kind: "scratch",
        parent_topic_id: null, source_session_id: req.proposal.source_session_id, topic_session_id: null,
        status: "pending_approval", outline: req.proposal.outline, features: [], attempts: [] };
    }
    return {};
  };
  F.rows = (first, last, prefix) => Array.from({ length: last - first + 1 }, (_, index) => {
    const seq = first + index;
    return { id: prefix + seq, session_id: "fixture-session", seq,
      role: seq % 2 ? "assistant" : "tool", content: "output " + seq, meta: "{}" };
  });
  F.tail = () => F.rows(4901, 5000, "tail-");
  F.setup = () => {
    $("pair").classList.add("hidden");
    $("app").classList.remove("hidden");
    S.current = "fixture-session";
    S.sessions = [{ id: S.current, name: "Fixture Session", updated_at: "2026-11-01T00:00:00Z" }];
    S.sessionLoad = { id: S.current, status: "loaded" };
    S.channel = {};
    S.ws = { readyState: 1 };
    S.local = true;
    S.relayReady = true;
    S.daemonOnline = true;
    S.view = "chat";
    S.topicsAvailable = true;
    S.topics = [];
    S.messages = F.tail();
    S.historyHasOlder = true;
    S.historyRevision = 12;
    S.editMessageId = null;
    S.drafts = {};
    renderHistory();
    renderComposer();
  };
  F.editPages = () => {
    F.calls.length = 0;
    F.pages = [
      { messages: F.rows(4801, 4900, "middle-"), history_has_older: true, history_revision: 12 },
      { messages: F.rows(4701, 4800, "old-").map((message, index) => index === 49
        ? { ...message, id: "older-request", role: "user", content: "Earlier request outside the loaded page" } : message),
        history_has_older: false, history_revision: 12 },
    ];
  };
  F.edit = () => slash("edit");
  F.proposalPages = () => {
    F.calls.length = 0;
    F.proposals.length = 0;
    S.editMessageId = null;
    $("input").value = "";
    S.messages = F.tail();
    S.historyHasOlder = true;
    S.historyRevision = 12;
    renderComposer();
    const middle = F.rows(4801, 4900, "middle-");
    middle[49] = { id: "middle-request", session_id: S.current, seq: 4850, role: "user", content: "Request from the middle page", meta: "{}" };
    middle[54] = { id: "generated", session_id: S.current, seq: 4855, role: "user", generated_by: "topic_kickoff", content: "Generated instructions", meta: "{}" };
    const old = F.rows(4701, 4800, "old-");
    old[49] = { id: "old-request", session_id: S.current, seq: 4750, role: "user", content: "Older user request", meta: "{}" };
    F.pages = [
      { messages: middle, history_has_older: true, history_revision: 12 },
      { messages: old, history_has_older: false, history_revision: 12 },
    ];
  };
  F.propose = () => proposeTopic();
  F.state = () => ({ messageCount: S.messages.length, editMessageId: S.editMessageId,
    messages: S.messages.map(message => message.id), calls: structuredClone(F.calls), proposals: structuredClone(F.proposals) });
"""


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def check(page):
    page.set_default_timeout(10000)
    page.evaluate("__offpageActions.setup()")
    page.evaluate("__offpageActions.editPages()")
    page.evaluate("__offpageActions.edit()")
    expect(page.locator("#input")).to_have_value("Earlier request outside the loaded page")
    state = page.evaluate("__offpageActions.state()")
    assert state["editMessageId"] == "older-request"
    assert state["messageCount"] == 100
    assert [call["before_seq"] for call in state["calls"]] == [4901, 4801]

    page.evaluate("__offpageActions.proposalPages()")
    page.evaluate("() => { void __offpageActions.propose(); }")
    dialog = page.locator("#ask-backdrop")
    expect(dialog).to_be_visible()
    expect(dialog.locator("#ask-title")).to_have_text("Create a topic for focused work")
    expect(dialog).to_contain_text("Older user request")
    expect(dialog).to_contain_text("Request from the middle page")
    expect(dialog).not_to_contain_text("Generated instructions")
    choices = dialog.locator("#ask-body input[type=checkbox]")
    expect(choices).to_have_count(2)
    assert not choices.nth(0).is_checked() and choices.nth(1).is_checked()
    dialog.get_by_label("Topic name").fill("Off-page requests")
    choices.nth(0).check()
    page.locator("#ask-ok").click()
    page.wait_for_function("__offpageActions.proposals.length === 1")
    state = page.evaluate("__offpageActions.state()")
    proposal = state["proposals"][0]["proposal"]
    assert proposal["message_ids"] == ["old-request", "middle-request"]
    assert state["messageCount"] == 100
    assert [call["type"] for call in state["calls"]] == [
        "get_session_page", "get_session_page", "propose_topic",
    ], state["calls"]
    print("PASS /edit and topic picker fetch off-page requests with bounded pages without replacing the transcript")


def run():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=str(ROOT / "web")))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(executable_path=chromium_executable(playwright), headless=True, args=["--no-sandbox"])
            page = browser.new_page(viewport={"width": 1000, "height": 900})

            def expose(route):
                source = (ROOT / "web/app.js").read_text()
                end = source.rfind("\n})();")
                assert end > 0
                route.fulfill(status=200, content_type="text/javascript", body=source[:end] + HOOK + source[end:])

            page.route("**/app.js*", expose)
            page.goto(f"http://127.0.0.1:{server.server_port}/")
            page.wait_for_function("!!window.__offpageActions")
            check(page)
            browser.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    run()
