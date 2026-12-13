"""Exercise a long transcript on Chromium's mobile profile with 4x CPU throttling."""
import functools
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import tempfile
import threading

from playwright.sync_api import sync_playwright
from browser_fixture import chromium_executable


class QuietHandler(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def assert_window(page):
    # The visible DOM alone does not establish that detached nodes were evicted.
    mounted = page.locator("#transcript .msg").evaluate_all("els => els.map(e => e.dataset.messageId)")
    assert 1 < len(mounted) <= 16, mounted
    assert sorted(page.evaluate("fixtureCachedIds()")) == sorted(mounted), mounted


def check_lazy_diagram(page, vendor):
    page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
    row = page.locator('[data-message-id="fixture-486"]')
    assert row.get_by_role("button", name="Show message", exact=True).count() == 1
    assert row.locator(".md, .diagram").count() == 0
    assert not vendor, vendor
    row.evaluate("el => el.scrollIntoView()")
    return row


def check_diagram_image(row):
    image = row.locator(".diagram-img")
    image.wait_for(state="visible")
    assert image.evaluate("async img => { await img.decode(); return img.naturalWidth > 0; }")


def check_cold_diagram(page, vendor):
    # A genuinely visible fence on a fresh, unrestricted page. The offscreen
    # case alone never exercises the first evaluation of the vendored script.
    page.evaluate("prepareFixture(false); fixtureSwapDiagram()")
    field = page.locator("#input")
    field.tap()
    page.evaluate("""() => {
      const field = document.querySelector("#input");
      window.fixtureKeys = [];
      field.addEventListener("keydown", e => {
        if (e.isTrusted) fixtureKeys.push(performance.now() - e.timeStamp);
      });
      field.addEventListener("input", e => {
        if (!e.isTrusted) return;
        const value = field.value;
        // Two frames give the browser a paint opportunity after each edit.
        requestAnimationFrame(() => requestAnimationFrame(() => { window.fixturePaintedValue = value; }));
      });
    }""")
    page.evaluate("openFixtureHistory()")
    page.keyboard.press("a")
    row = page.locator('[data-message-id="fixture-499"]')
    source = row.locator(".diagram-src")
    source.wait_for(state="visible")
    page.wait_for_function("window.fixturePaintedValue === 'a'")
    assert source.evaluate("""el => {
      const r = el.getBoundingClientRect(), t = document.querySelector("#transcript").getBoundingClientRect();
      return r.top < t.bottom && r.bottom > t.top;
    }"""), "Diagram source was outside the transcript viewport"
    page.keyboard.press("b")
    page.wait_for_function("window.fixturePaintedValue === 'ab'")
    assert field.input_value() == "ab" and field.evaluate("el => el === document.activeElement")
    assert "A-->B" in source.text_content()
    assert_window(page)
    assert not vendor and page.evaluate("!window.mermaid && !document.querySelector('script[src*=mermaid]')")
    tasks, delays = page.evaluate("[finishFixtureTasks(), fixtureKeys]")
    assert max(tasks, default=0) <= 200, tasks
    assert len(delays) == 2 and max(delays) <= 200, delays
    print("Visible cold diagram: long tasks (ms)", tasks, "trusted key delays (ms)", [round(d, 1) for d in delays])

    # The expensive first render is opt-in; do not count it as a fast action.
    page.evaluate("startFixtureTasks()")
    row.get_by_role("button", name="Render diagram", exact=True).tap()
    check_diagram_image(row)
    print("Explicit first render: long tasks (ms)", page.evaluate("finishFixtureTasks()"))
    assert len(vendor) == 1 and field.input_value() == "ab"
    page.evaluate("reopenFixture('warm')")
    check_diagram_image(row)
    assert len(vendor) == 1
    assert_window(page)
    # A loaded renderer must not override the user's data-saving policy.
    for kind in ("slow-2g", "2g", "3g", "saveData"):
        page.evaluate("kind => reopenFixture(kind, 500, kind)", kind)
        source.wait_for(state="visible")
        assert row.get_by_role("button", name="Render diagram", exact=True).count() == 1
        assert not row.locator(".diagram-img").count()


def check_live_diagrams(page, vendor):
    # The last fence has no following blank line. Streaming leaves it as raw
    # text; the first actual diagram is built by the committed assistant row.
    for kind, connection in (("message_complete", "4g"), ("message_appended", "4g"),
                             ("message_complete", "saveData"), ("message_appended", "3g")):
        page.reload()
        vendor.clear()
        page.evaluate("""kind => {
          prepareFixture(false); fixtureSwapDiagram(); reopenFixture("live", 500, kind);
          fixtureStartRun(); fixtureUnrelatedDiagrams(); fixtureStreamDiagram();
        }""", connection)
        old = page.locator('[data-message-id="fixture-499"] .diagram-src')
        old.wait_for(state="visible")
        page.locator('[data-message-id="fixture-stale"] .diagram-src').wait_for(state="visible")
        page.locator('[data-message-id="fixture-497"] .diagram-src').wait_for(state="visible")
        page.wait_for_function('document.querySelector("#live .stream-tail")?.textContent.endsWith("```")')
        assert not vendor and not page.locator("#live .diagram").count()
        page.evaluate("kind => fixtureCommitDiagram(kind)", kind)
        row = page.locator('[data-message-id="fixture-500"]')
        if connection == "4g":
            check_diagram_image(row)
            assert len(vendor) == 1, vendor
        else:
            row.locator(".diagram-src").wait_for(state="visible")
            assert not vendor, vendor
        assert old.is_visible(), "A live reply must not opt old siblings into rendering"
        assert_window(page)
    print("Live final-fence diagrams: fast completion/append auto; slow and Save-Data source")


def check_parked_diagrams(page, vendor):
    # A saved reply outside the window is not a live render on a later visit.
    for kind in ("message_complete", "message_appended"):
        page.reload()
        vendor.clear()
        page.evaluate("prepareFixture(false); fixtureSwapDiagram(); openFixtureHistory(); fixtureStartRun()")
        page.wait_for_selector('[data-message-id="fixture-499"] .diagram-src', state="visible")
        if kind == "message_complete":
            keyboard_paging(page)
            page.wait_for_selector('[data-message-id="fixture-499"]', state="detached")
        page.evaluate("fixtureStreamDiagram()")
        page.wait_for_function('document.querySelector("#live .stream-tail")?.textContent.endsWith("```")')
        if kind == "message_complete":
            assert not page.evaluate("fixtureFollowing()")
            page.evaluate("fixtureCommitDiagram('message_complete')")
        else:
            # The reader pages away after the event but before its queued paint.
            assert page.evaluate("fixtureFollowing()")
            page.get_by_role("button", name="Show earlier messages").evaluate("""button => {
                fixtureCommitDiagram("message_appended");
                button.click();
            }""")
        page.wait_for_function("fixtureCommitted()")
        row = page.locator('[data-message-id="fixture-500"]')
        assert not row.count() and not page.evaluate("fixtureFollowing()")
        assert not vendor, vendor
        if kind == "message_complete":
            page.locator("#jump").tap()
        else:
            later = page.get_by_role("button", name="Show later messages")
            for _ in range(2):
                if not row.count():
                    later.press("Enter")
        row.locator(".diagram").wait_for(state="attached")
        assert row.locator(".diagram-src").is_visible(), kind
        assert not vendor and page.evaluate("!window.mermaid && !document.querySelector('script[src*=mermaid]')")
        assert_window(page)
        render = row.get_by_role("button", name="Render diagram", exact=True)
        if kind == "message_complete":
            render.tap()
        else:
            render.press("Enter")
        check_diagram_image(row)
        assert len(vendor) == 1, vendor
    print("Parked final-fence diagrams: cold source on Jump and paging until explicit render")


def check_visible_disclosure(page):
    page.evaluate("fixtureFollow(); fixtureUpdateTool('First sample')")
    chip = page.locator('[data-message-id="fixture-499"] details.result')
    assert chip.locator("pre").count() == 0
    chip.locator("summary").tap()
    assert chip.locator("pre").text_content() == "First sample"
    # A new message moves the window, but the open result remains mounted.
    page.evaluate("fixtureAppend()")
    assert_window(page)
    assert chip.evaluate("node => node.open")
    assert chip.locator("pre").text_content() == "First sample"
    # A changed visible message needs a new body without losing disclosure.
    page.evaluate("fixtureUpdateTool('Revised sample')")
    assert chip.evaluate("node => node.open")
    assert chip.locator("pre").text_content() == "Revised sample"
    assert_window(page)


def reading_position(page):
    return page.evaluate("""() => {
      const box = document.querySelector("#transcript").getBoundingClientRect();
      const row = [...document.querySelectorAll("#transcript [data-message-id]")]
        .find(node => node.getBoundingClientRect().bottom > box.top + 1);
      return [row.dataset.messageId, row.getBoundingClientRect().top - box.top];
    }""")


def check_parked_output(page, streamed):
    page.reload()
    page.evaluate("prepareFixture(); openFixtureHistory(); fixtureStartRun()")
    page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
    keyboard_paging(page)
    page.wait_for_selector('[data-message-id="fixture-499"]', state="detached")
    page.wait_for_timeout(250)
    before = reading_position(page)
    jump = page.locator("#jump")
    assert jump.is_hidden()
    if streamed:
        page.evaluate("fixtureStream()")
        jump.wait_for(state="visible")
        assert reading_position(page) == before
    page.evaluate("fixtureComplete()")
    page.wait_for_function("fixtureCommitted()")
    page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
    assert reading_position(page) == before
    assert page.locator('[data-message-id="fixture-500"]').count() == 0
    assert jump.is_visible(), "A persisted off-window message lost the New output button"
    jump.tap()
    page.wait_for_selector('[data-message-id="fixture-500"] .md', state="visible")
    latest = page.locator('[data-message-id="fixture-500"]')
    assert "Latest sample" in latest.inner_text()
    assert latest.evaluate("""node => {
      const visible = document.querySelector("#transcript").getBoundingClientRect();
      const rect = node.getBoundingClientRect();
      return rect.top < visible.bottom && rect.bottom > visible.top;
    }""")
    assert page.evaluate("fixtureFollowing()") and jump.is_hidden()
    assert_window(page)


def check_tall_placeholder(page):
    page.evaluate("fixtureFollow(); fixtureTall()")
    page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
    page.locator("#transcript").hover()
    page.mouse.wheel(0, -140)
    page.wait_for_function("fixturePaused()")
    page.wait_for_timeout(250)
    row = page.locator('[data-message-id="fixture-484"]')
    button = row.get_by_role("button", name="Show message", exact=True)
    assert button.count() == 1
    assert row.evaluate("e => e.getBoundingClientRect().bottom < document.querySelector('#transcript').getBoundingClientRect().top")
    before = reading_position(page)
    button.evaluate("e => e.click()")
    page.wait_for_function("""document.querySelector('[data-message-id="fixture-484"]').getBoundingClientRect().height > 3000""")
    page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
    assert reading_position(page) == before
    assert page.locator("#jump").is_hidden()
    assert_window(page)


def check_saved_passage(page):
    page.reload()
    page.evaluate("prepareFixture(); fixturePassage(); openFixtureHistory()")
    page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
    for _ in range(4):
        page.get_by_role("button", name="Show earlier messages").press("Enter")
    row = page.locator('[data-message-id="fixture-459"]')
    paragraph = row.locator("p").nth(130)
    paragraph.wait_for(state="attached")
    page.locator("#transcript").hover()
    page.wait_for_timeout(250)
    offset = "p => p.getBoundingClientRect().top - document.querySelector('#transcript').getBoundingClientRect().top"
    page.mouse.wheel(0, round(paragraph.evaluate(offset)) + 12)
    page.wait_for_function("fixtureAtPassage()")
    before = paragraph.evaluate(offset)
    assert abs(before) < 50, before
    page.evaluate("openPrintHistory()")
    assert row.count() == 0
    page.evaluate("openFixtureHistory()")
    page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
    assert paragraph.count() == 1, "The bookmarked paragraph is still an off-screen placeholder"
    after = paragraph.evaluate(offset)
    assert abs(after - before) <= 1, (before, after)
    assert page.locator("#jump").is_hidden()
    assert_window(page)


def check_long_turn(page):
    page.reload()
    page.evaluate("prepareFixture(); fixtureLongTurn(); openFixtureHistory()")
    summary = page.locator('[data-message-id="fixture-499"] details.result summary')
    summary.wait_for(state="visible")
    summary.focus()
    page.keyboard.press("Enter")
    assert summary.evaluate("node => document.activeElement === node && node.parentElement.open")
    page.evaluate("fixtureComplete()")
    page.wait_for_function("fixtureCommitted()")
    page.wait_for_selector('[data-message-id="fixture-500"] .md', state="visible")
    assert summary.evaluate("""node => document.activeElement === node && node.parentElement.open &&
      node.closest("[data-turn-id]").dataset.turnId === "fixture-476" &&
      node.getBoundingClientRect().bottom > document.querySelector("#transcript").getBoundingClientRect().top"""), \
        "A window shift detached the focused tool disclosure or changed its turn"
    assert_window(page)


def check_omitted_edit(page):
    page.reload()
    page.evaluate("prepareFixture(); openFixtureHistory()")
    page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
    keyboard_paging(page)
    jump = page.locator("#jump")
    page.wait_for_selector('[data-message-id="fixture-497"]', state="detached")
    before = reading_position(page)
    # A duplicate completion and an earlier correction are not new output below.
    page.evaluate("fixtureCorrect(497); fixtureCorrect(31, 'Earlier edit')")
    page.wait_for_function("fixturePainted()")
    assert jump.is_hidden()
    page.evaluate("fixtureCorrect(497, 'Corrected answer')")
    page.wait_for_function("fixturePainted()")
    assert reading_position(page) == before
    assert jump.is_visible(), "Correcting an omitted non-tail message lost New output"
    jump.tap()
    page.wait_for_selector('[data-message-id="fixture-497"] .md', state="attached")
    assert "Corrected answer" in page.locator('[data-message-id="fixture-497"]').inner_text()
    assert page.evaluate("fixtureFollowing()") and jump.is_hidden()
    keyboard_paging(page)
    assert jump.is_hidden(), "Paging back over old content must not create an unread badge"
    assert_window(page)


def check_placeholder_focus(page, observed):
    page.reload()
    page.evaluate("prepareFixture(); openFixtureHistory()")
    page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
    row = page.locator('[data-message-id="fixture-485"]')
    button = row.get_by_role("button", name="Show message", exact=True)
    button.evaluate("node => node.focus({preventScroll:true})")
    if observed:
        row.evaluate("node => node.scrollIntoView()")
    else:
        page.keyboard.press("Enter")
    row.locator(".md").wait_for(state="attached")
    page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
    assert row.evaluate("node => document.activeElement === node"), "Focus left the revealed message"
    assert_window(page)


def check_retained_window(page):
    page.reload()
    page.evaluate("prepareFixture(); openFixtureHistory()")
    keyboard_paging(page)
    assert page.evaluate("fixtureShorten()"), "A shortened transcript retained the omitted history"
    assert page.locator("#transcript .msg").count() == 10


def check_geometry_cost(page):
    page.reload()
    page.evaluate("prepareFixture()")
    cost = page.evaluate("fixtureGeometry()")
    # Count indexed reads, not milliseconds: four paints move 16 boundary
    # messages in total and must not re-scan a 10,000-row assistant/Tool turn.
    assert cost["reads"] < 250 and cost["reused"], cost
    assert cost["first"] == "large-1" and cost["below"] == 4984, cost
    assert cost["changed"] == "large-5000", cost
    assert page.locator("#jump").is_hidden()
    assert_window(page)


def keyboard_paging(page):
    for direction in ("earlier", "earlier", "later"):
        page.get_by_role("button", name=f"Show {direction} messages").press("Enter")
        page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
        assert page.evaluate("""() => {
          const row = document.activeElement, viewport = document.querySelector("#transcript").getBoundingClientRect();
          const rect = row.getBoundingClientRect();
          return row.matches(".msg") && rect.bottom > viewport.top && rect.top < viewport.bottom;
        }"""), f"Keyboard paging {direction} left the focus outside the visible transcript"
        assert_window(page)


root = Path(__file__).resolve().parent / "web"
server = ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(QuietHandler, directory=str(root)))
thread = threading.Thread(target=server.serve_forever, daemon=True)
thread.start()
try:
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=chromium_executable(playwright))
        page = browser.new_page(**playwright.devices["Pixel 5"], service_workers="block")
        cdp = page.context.new_cdp_session(page)
        cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
        script = (root / "app.js").read_text()
        end = script.rindex("\n})();")
        hook = r"""
        window.prepareFixture = (saveData = true) => {
          Object.defineProperty(navigator, "connection", {configurable:true, value:{saveData,effectiveType:"4g"}});
          S.daemonOnline = true;
          S.view = "chat";
          $("pair").classList.add("hidden");
          $("app").classList.remove("hidden");
          $("view-chat").classList.remove("hidden");
          const messages = Array.from({length:500}, (_, index) => ({
            id: "fixture-" + index, seq:index, role:index % 25 === 11 || index % 2 ? "assistant" : "user",
            content:index % 25 === 11 ? "```mermaid\ngraph LR\n A-->B\n```" : "A short **example** with an inline `token`.",
            created_at:"2026-01-01T00:00:00Z"
          }));
          renderHistory();
          window.fixtureCachedIds = () => Array.from(rendered.keys());
          window.fixtureSwapDiagram = () => {
            [messages[486].content, messages[499].content] = [messages[499].content, messages[486].content];
            if (messages.length !== 500 || messages.filter(m => m.content.startsWith("```mermaid")).length !== 20)
              throw new Error("Expected 500 messages and 20 diagrams");
          };
          window.reopenFixture = (id, count = 500, kind = "4g", nested = false) => {
            Object.assign(navigator.connection, {saveData:kind === "saveData", effectiveType:kind === "saveData" ? "4g" : kind});
            S.current = id;
            S.messages = messages.slice(-count);
            if (nested) {
              const m = S.messages.at(-1);
              S.messages[count - 1] = {...m, content:"> - " + m.content.replaceAll("\n", "\n>   ")};
            }
            renderHistory();
          };
          const event = (type, extra = {}) => onEvent({type, session_id:S.current, run_id:"sample", ...extra});
          window.fixtureStartRun = () => event("run_started");
          window.fixtureUnrelatedDiagrams = () => {
            // A historical correction and another Run's completion must not
            // inherit the active Run's permission to load the renderer.
            event("message_complete", {message:{...messages[497], content:messages[499].content}});
            event("message_complete", {run_id:"previous", message:{...messages[499], id:"fixture-stale", seq:500}});
          };
          window.fixtureStreamDiagram = () => event("message_delta", {delta:messages[499].content});
          window.fixtureCommitDiagram = type => {
            const message = {...messages[499], id:"fixture-500", seq:501};
            if (type === "message_appended") onEvent({type, session_id:S.current, message});
            else event(type, {message});
            event("run_finished", {status:"completed"});
          };
          window.fixtureStream = () => event("message_delta", {delta:"Latest sample"});
          window.fixtureComplete = () => event("message_complete", {message:{
            ...S.messages[499], id:"fixture-500", seq:500, role:"assistant", content:"Latest sample"
          }});
          window.fixtureCommitted = () => S.messages.at(-1)?.id === "fixture-500" && !S.streaming && !eventPaint;
          window.fixturePaused = () => !S.follow && reading.anchor && !reading.inputFrame;
          window.fixtureFollowing = () => S.follow;
          window.fixturePassage = () => {
            messages[459].content = Array.from({length:170}, (_, i) => "Passage " + i + ". A sample paragraph.").join("\n\n");
          };
          window.fixtureAtPassage = () => !reading.inputFrame && !S.follow &&
            reading.anchor?.candidates[0]?.id === "fixture-459" && reading.anchor.candidates[0].block >= 120;
          window.fixtureLongTurn = () => {
            messages[475].role = "user";
            for (let i = 476; i < 500; i++) {
              const role = i === 476 ? "assistant" : i === 480 ? "user" : "tool";
              messages[i] = {...messages[i], role, generated_by:i === 480 ? "workflow" : null,
                content:"Sample " + i, meta:'{"name":"example"}'};
            }
          };
          window.fixtureCorrect = (i, content = messages[i].content) =>
            event("message_complete", {message:{...messages[i], content}});
          window.fixturePainted = () => !eventPaint;
          window.fixtureShorten = () => {
            const view = historyRender.window;
            if (!view.below.size) throw new Error("Expected an omitted range");
            S.messages = S.messages.slice(0, 10);
            renderHistory();
            return !historyRender.window && view.below.size === 0 && !view.source && !view.cache;
          };
          window.fixtureGeometry = () => {
            let reads = 0;
            S.current = "large";
            const source = Array.from({length:10000}, (_, i) => ({
              ...messages[1], id:"large-" + i, seq:i, role:i === 0 ? "user" : i % 2 ? "assistant" : "tool",
              content:"Sample " + i, meta:'{"name":"example"}'
            }));
            S.messages = new Proxy(source, {get(target, key) {
              if (typeof key === "string" && /^\d+$/.test(key)) reads++;
              return target[key];
            }});
            renderHistory();
            S.follow = false;
            const view = historyRender.window;
            view.start = 5000;
            renderHistory();
            const below = view.below;
            reads = 0;
            for (const delta of [0, 8, -8, 0]) {
              view.start += delta;
              renderHistory();
            }
            const first = () => $("transcript").querySelector("[data-turn-id]").dataset.turnId;
            const cost = {reads, reused:view.below === below, below:view.below.size, first:first()};
            // A real record change must invalidate the cached turn boundary.
            source[4999] = {...source[4999], role:"user"};
            renderHistory({newContent:true});
            return {...cost, changed:first()};
          };
          window.fixtureTall = () => {
            S.messages[484] = {...S.messages[484], content:"A tall sample paragraph. ".repeat(700)};
            renderHistory();
          };
          window.fixtureUpdateTool = content => {
            S.messages[499] = {...S.messages[499], role:"tool", content, meta:'{"name":"example"}'};
            renderHistory();
          };
          window.fixtureAppend = () => {
            S.messages.push({...S.messages[498], id:"fixture-500", seq:500});
            renderHistory({newContent:true});
          };
          window.openPrintHistory = () => {
            S.current = "print";
            S.messages = Array.from({length:80}, (_, index) => ({
              id:"print-" + index, seq:index, role:index % 2 ? "assistant" : "user",
              content:"PrintableRow" + index + "End", created_at:"2026-01-01T00:00:00Z"
            }));
            renderHistory();
          };
          window.startFixtureTasks = () => {
            const tasks = [];
            const observer = new PerformanceObserver(list => tasks.push(...list.getEntries().map(entry => entry.duration)));
            observer.observe({type:"longtask"});
            window.finishFixtureTasks = () => {
              tasks.push(...observer.takeRecords().map(entry => entry.duration));
              observer.disconnect();
              return tasks;
            };
          };
          window.openFixtureHistory = () => {
            startFixtureTasks();
            S.current = "budget";
            S.messages = messages;
            window.fixtureFollow = resumeReadingFollow;
            renderHistory();
          };
        };
        """
        page.route("**/app.js*", lambda route: route.fulfill(body=script[:end]+hook+script[end:], content_type="text/javascript"))
        vendor = []
        page.on("request", lambda request: vendor.append(request.url) if "mermaid.min.js" in request.url else None)
        page.goto(f"http://127.0.0.1:{server.server_port}/")
        check_cold_diagram(page, vendor)
        page.reload()
        vendor.clear()
        page.evaluate("prepareFixture()")
        # Start from the visible, settled chat shell, as for a session switch.
        page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
        page.evaluate("openFixtureHistory()")
        page.wait_for_selector(".msg .md", state="attached")
        page.wait_for_timeout(500)
        tasks = page.evaluate("finishFixtureTasks()")
        assert max(tasks, default=0) <= 200, tasks
        assert_window(page)
        assert page.locator(".msg .bubble").count() <= 64
        for _ in range(2):
            page.locator("#transcript").hover()
            page.mouse.wheel(0, -3000)
            page.wait_for_timeout(300)
        assert page.locator('[data-message-id="fixture-499"]').count() == 0
        assert_window(page)
        page.evaluate("fixtureFollow()")
        page.wait_for_selector('[data-message-id="fixture-499"]', state="attached")
        # A data-saving user can still explicitly request the local renderer.
        check_lazy_diagram(page, vendor)
        button = page.get_by_role("button", name="Render diagram", exact=True).first
        button.wait_for(state="attached")
        assert not vendor, vendor
        button.evaluate("el=>el.click()")
        page.wait_for_selector(".diagram-img", state="attached")
        assert len(vendor) == 1, vendor
        print("500 messages, 20 diagrams, 4x CPU throttle; longest observed task", max(tasks, default=0), "ms")
        # Printing must include even unvisited rows, not a page of blank
        # spacers and just the tail. Screen mode must remain windowed.
        cdp.send("Emulation.setCPUThrottlingRate", {"rate": 1})
        page.evaluate("openPrintHistory()")
        page.wait_for_selector('[data-message-id="print-79"] .md', state="attached")
        page.locator("#transcript").hover()
        page.mouse.wheel(0, -3000)
        page.wait_for_selector('[data-message-id="print-79"]', state="detached")
        page.wait_for_timeout(300)
        top = page.locator("#transcript").evaluate("e => e.scrollTop")
        rows = page.locator(".msg").evaluate_all("els => els.map(e => e.dataset.messageId)")
        assert 1 < len(rows) <= 16
        with tempfile.TemporaryDirectory(prefix="formless-print-history-") as directory:
            output = Path(directory)
            pdf, extracted = output / "transcript.pdf", output / "transcript.txt"
            page.pdf(path=str(pdf), format="A4", print_background=True)
            subprocess.run(["pdftotext", "-enc", "UTF-8", str(pdf), str(extracted)], check=True)
            text = extracted.read_text(encoding="utf-8")
        missing = [index for index in range(80) if f"PrintableRow{index}End" not in text]
        assert not missing, (missing, text[-350:])
        assert "Show earlier messages" not in text
        page.wait_for_function("document.querySelectorAll('.msg').length <= 16")
        after_top = page.locator("#transcript").evaluate("e => e.scrollTop")
        after_rows = page.locator(".msg").evaluate_all("els => els.map(e => e.dataset.messageId)")
        assert after_rows == rows, (top, rows, after_top, after_rows)
        assert abs(after_top - top) <= 1, (top, after_top)
        page.evaluate("fixtureFollow()")
        page.wait_for_selector('[data-message-id="print-79"] .md', state="attached")
        keyboard_paging(page)
        check_live_diagrams(page, vendor)
        check_parked_diagrams(page, vendor)
        # On an unrestricted connection the same mounted, distant diagram
        # should not even build its Markdown until it approaches the viewport.
        page.reload()
        vendor.clear()
        page.evaluate("prepareFixture(false); openFixtureHistory()")
        row = check_lazy_diagram(page, vendor)
        row.locator(".diagram-src").wait_for(state="visible")
        assert not vendor
        # The same cold policy includes nested fences at exactly 64 rows.
        page.evaluate("fixtureSwapDiagram(); reopenFixture('boundary', 64, '4g', true)")
        tail = page.locator('[data-message-id="fixture-499"]')
        tail.locator("blockquote li .diagram-src").wait_for(state="visible")
        assert not vendor
        # A shorter history still loads automatically. With the renderer now
        # warm, a long history also renders on approach without another tap.
        page.evaluate("reopenFixture('short', 63)")
        check_diagram_image(tail)
        assert len(vendor) == 1, vendor
        vendor.clear()
        page.evaluate("fixtureSwapDiagram(); reopenFixture('warm-scroll')")
        row = check_lazy_diagram(page, vendor)
        check_diagram_image(row)
        assert not vendor
        check_visible_disclosure(page)
        check_parked_output(page, streamed=True)
        check_parked_output(page, streamed=False)
        page.reload()
        page.evaluate("prepareFixture(); openFixtureHistory()")
        check_tall_placeholder(page)
        check_saved_passage(page)
        check_long_turn(page)
        check_omitted_edit(page)
        check_placeholder_focus(page, observed=False)
        check_placeholder_focus(page, observed=True)
        check_retained_window(page)
        check_geometry_cost(page)
        # An embedded browser without IntersectionObserver still bounds the
        # transcript. The mounted window builds eagerly and remains navigable.
        page.add_init_script("window.IntersectionObserver = undefined")
        page.reload()
        page.evaluate("prepareFixture(); openFixtureHistory()")
        page.wait_for_selector('[data-message-id="fixture-499"] .md', state="attached")
        assert_window(page)
        keyboard_paging(page)
        assert page.locator('[data-message-id="fixture-499"]').count() == 0
        assert_window(page)
        browser.close()
finally:
    server.shutdown()
    server.server_close()
    thread.join()
