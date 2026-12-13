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
          $("app").classList.remove("hidden");
          $("view-chat").classList.remove("hidden");
          const messages = Array.from({length:500}, (_, index) => ({
            id: "fixture-" + index, seq:index, role:index % 25 === 11 || index % 2 ? "assistant" : "user",
            content:index % 25 === 11 ? "```mermaid\ngraph LR\n A-->B\n```" : "A short **example** with an inline `token`.",
            created_at:"2026-01-01T00:00:00Z"
          }));
          renderHistory();
          window.fixtureCachedIds = () => Array.from(rendered.keys());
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
          window.openFixtureHistory = () => {
            const tasks = window.fixtureTasks = [];
            const observer = new PerformanceObserver(list => tasks.push(...list.getEntries().map(entry => entry.duration)));
            observer.observe({type:"longtask"});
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
        page.evaluate("prepareFixture()")
        # Start from the visible, settled chat shell, as for a session switch.
        page.evaluate("new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))")
        page.evaluate("openFixtureHistory()")
        page.wait_for_selector(".msg .md", state="attached")
        page.wait_for_timeout(500)
        tasks = page.evaluate("fixtureTasks")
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
        # On an unrestricted connection the same mounted, distant diagram
        # should not even build its Markdown until it approaches the viewport.
        page.reload()
        vendor.clear()
        page.evaluate("prepareFixture(false); openFixtureHistory()")
        row = check_lazy_diagram(page, vendor)
        row.locator(".diagram-img").wait_for(state="attached")
        assert len(vendor) == 1, vendor
        check_visible_disclosure(page)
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
