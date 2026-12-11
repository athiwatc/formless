"""Exercise Session/message links, offscreen find, disclosure expansion and Back in Chromium."""
import functools
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading

from playwright.sync_api import sync_playwright
from browser_fixture import chromium_executable


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


root = Path(__file__).resolve().parent / "web"
server = ThreadingHTTPServer(("127.0.0.1",0), functools.partial(Quiet, directory=str(root)))
thread = threading.Thread(target=server.serve_forever, daemon=True)
thread.start()
try:
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=chromium_executable(playwright))
        page = browser.new_page(**playwright.devices["Pixel 5"], permissions=["clipboard-read","clipboard-write"], service_workers="block")
        source = (root / "app.js").read_text()
        end = source.rindex("\n})();")
        hook = r"""
          window.prepareLinks = () => {
            $("app").classList.remove("hidden"); $("pair").classList.add("hidden");
            S.storageScope="fixture"; S.daemonOnline=true; S.channel={}; S.local=true; S.view="chat";
            S.sessions=[{id:"A",name:"First"},{id:"B",name:"Second"}];
            const data = Object.fromEntries(S.sessions.map(s=>[s.id,Array.from({length:200},(_,seq)=>({
              id:s.id+"-"+seq,seq,role:seq===5 ? "tool" : seq===6 ? "system-note" : "assistant",
              content:seq===5 ? "one searchable payload" : seq===150 ? "a second searchable message" :
                seq===85 ? "ข่าว" : seq===86 ? "ข้าว" : "Message "+seq,
              meta:seq===5 ? JSON.stringify({name:"fixture"}) : null
            }))]));
            S.current="A"; S.messages=data.A; S.sessionLoad={id:"A",status:"loaded"};
            request=async r=>r.type==="session_usage" ? {runs:0,total:{steps:0}} : {};
            act=async r=>r.type==="get_session" ? {session:S.sessions.find(s=>s.id===r.id),messages:data[r.id]} : null;
            window.showHits=(session="B")=>renderSearch([{session_id:session,session_name:session==="B"?"Second":"First",seq:5,snippet:"searchable",role:"tool"}],"searchable");
            window.fixtureModal=()=>modal("Test modal","Body");
            renderHistory(); renderChrome(); S.navigation.changed();
          };
        """
        page.route("**/app.js*", lambda route: route.fulfill(body=source[:end]+hook+source[end:], content_type="text/javascript"))
        page.goto(f"http://127.0.0.1:{server.server_port}/")
        page.evaluate("prepareLinks()")
        page.keyboard.press("Control+f")
        query = page.get_by_role("searchbox",name="Find in Session")
        query.fill("searchable")
        page.wait_for_selector('[data-message-id="A-5"] details[open] mark.message-find-match')
        assert page.locator("#message-find-count").inner_text() == "1 of 2"
        query.press("Enter")
        page.wait_for_selector('[data-message-id="A-150"] mark.message-find-match')
        query.fill("ข้าว")
        assert page.locator("#message-find-count").inner_text() == "1 of 1", page.locator("#message-find-count").inner_text()
        page.wait_for_selector('[data-message-id="A-86"] mark.message-find-match')
        page.emulate_media(media="print")
        assert not page.locator("#message-find").is_visible(), "Find controls should not print"
        page.emulate_media(media="screen")
        assert page.locator("#message-find").is_visible()
        query.press("Escape")
        assert not page.locator("#message-find").is_visible()
        page.evaluate("location.hash='s=A&m=5'")
        row = page.locator('[data-message-id="A-5"]')
        page.wait_for_selector('[data-message-id="A-5"].message-target details[open]')
        row.locator(".msg-menu").evaluate("el=>el.click()")
        page.get_by_role("menuitem", name="Copy link", exact=True).click()
        assert page.evaluate("navigator.clipboard.readText()").endswith("/#s=A&m=5")
        # Persisted system notes have a sequence, but no edit or fork action.
        page.evaluate("location.hash='s=A&m=6'")
        note = page.locator('[data-message-id="A-6"].message-target')
        note.wait_for(state="attached", timeout=5000)
        note.locator(".msg-menu").evaluate("el=>el.click()", timeout=2500)
        assert page.get_by_role("menuitem", name="Fork from here").count() == 0
        page.get_by_role("menuitem", name="Copy link", exact=True).click()
        assert page.evaluate("navigator.clipboard.readText()").endswith("/#s=A&m=6")
        page.get_by_role("button",name="Sessions",exact=True).click()
        page.evaluate("showHits('A')")
        page.locator("#search-results .hit").click()
        page.wait_for_selector('[data-message-id="A-5"] mark.message-find-match')
        assert not page.locator("#sidebar").evaluate("el=>el.classList.contains('open')"), "same-Session hit left drawer covering the destination"
        page.get_by_role("button",name="Sessions",exact=True).click()
        page.evaluate("showHits()")
        page.locator("#search-results .hit").click()
        page.wait_for_selector('[data-message-id="B-5"] mark.message-find-match')
        page.evaluate("() => { fixtureModal(); }")
        page.get_by_role("dialog",name="Test modal").wait_for()
        page.go_back()
        page.get_by_role("dialog",name="Test modal").wait_for(state="detached")
        assert page.locator('[data-message-id="B-5"]').count() == 1
        page.go_back()
        page.wait_for_selector('[data-message-id^="A-"]', state="attached")
        page.wait_for_function("document.querySelector('#sidebar').classList.contains('open')")
        page.go_back()
        page.wait_for_function("!document.querySelector('#sidebar').classList.contains('open')")
        print("PASS in-session find across windowed rows, deep link, copied message address, search landing, modal/drawer/Session Back")
        browser.close()
finally:
    server.shutdown()
    server.server_close()
    thread.join()
