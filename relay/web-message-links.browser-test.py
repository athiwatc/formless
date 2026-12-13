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
        errors = []
        page.on("pageerror", lambda error: errors.append(str(error)))
        diagrams = []
        page.on("request", lambda request: diagrams.append(request.url) if "/vendor/mermaid.min.js" in request.url else None)
        page.set_default_timeout(6000)
        source = (root / "app.js").read_text()
        end = source.rindex("\n})();")
        hook = r"""
          window.prepareLinks = () => {
            $("app").classList.remove("hidden"); $("pair").classList.add("hidden");
            S.storageScope="fixture"; S.daemonOnline=true; S.channel={}; S.local=true; S.view="chat";
            S.sessions=[{id:"A",name:"First"},{id:"B",name:"Second"},{id:"C",name:"Third"}];
            const data = Object.fromEntries(S.sessions.map(s=>[s.id,Array.from({length:200},(_,seq)=>({
              id:s.id+"-"+seq,seq,role:seq===5 ? "tool" : seq===6 ? "system-note" : "assistant",
              content:seq===5 ? "one searchable payload" : seq===150 ? "a second searchable message" :
                seq===85 ? "ข่าว" : seq===86 ? "ข้าว" : "Message "+seq,
              meta:seq===5 ? JSON.stringify({name:"fixture"}) : null
            }))]));
            data.A[20].content="the build **passed** today";
            data.A[21].content="the build passed again";
            Object.assign(data.A[22], {role:"tool",content:'{"result":"done done"}',meta:'{"name":"fixture"}'});
            Object.assign(data.A[30], {role:"tool", content:"output line\n".repeat(400)+"lowerhit"});
            data.A[31].meta = JSON.stringify({tool_calls:[{function:{name:"fixture",
              arguments:JSON.stringify({items:Array(200).fill("padding"), end:"lowerhit lowerhit"}, null, 2)}}]});
            Object.assign(data.A[32], {role:"user", generated_by:"topic_kickoff", content:"inside generated instructions"});
            data.A[37].content=Array.from({length:120},(_,i)=>"Long paragraph "+i).join("\n\n");
            S.current="A"; S.messages=data.A; S.sessionLoad={id:"A",status:"loaded"};
            const historyReply = r => {
              const messages = data[r.id];
              const session = S.sessions.find(s=>s.id===r.id);
              if (r.type==="get_session") return {session,messages};
              const prior = r.before_seq == null ? messages : messages.filter(m=>m.seq<r.before_seq);
              const page = r.after_seq != null ? messages.filter(m=>m.seq>r.after_seq) : prior.slice(-r.limit);
              return {session,messages:page,history_has_older:r.after_seq == null && prior.length>page.length,history_revision:0};
            };
            request=async r=>r.type==="get_session_page" || r.type==="get_session" ? historyReply(r) :
              r.type==="session_usage" ? {runs:0,total:{steps:0}} :
              r.type==="get_proposals_snapshot" || r.type==="get_tools_snapshot" ?
                (r.known_version===r.type ? {version:r.type,unchanged:true} : {version:r.type,unchanged:false,value:[]}) :
              r.type==="list_description_reviews" ? [] : {};
            act=async r=>r.type==="get_session" ? historyReply(r) : null;
            window.showHits=(session="B")=>renderSearch([{session_id:session,session_name:session==="B"?"Second":"First",seq:5,snippet:"searchable",role:"tool"}],"searchable");
            window.fixtureModal=(title="Test modal")=>modal(title,"Body");
            window.fixtureRelay = local => {
              S.local=local;
              rememberedSecret=()=>"fixture-only";
              return sessionLink(S.sessions[0]);
            };
            window.fixtureAppend = () => {
              const message = {id:"A-200", seq:200, role:"assistant", content:"Later answer", meta:"{}"};
              data.A = [...data.A, message];  // Subsequent get_session returns the completion, too.
              onEvent({type:"message_complete", session_id:"A", message});
            };

            window.fixtureRerun = () => {
              data.A = data.A.map(m=>m.seq===5 ? {...m,id:"replacement+5&v=2",content:"Different answer"} : m);
              onEvent({type:"messages_edited",session_id:"A"});
            };
            window.deleteSecond = () => onEvent({type:"session_deleted",id:"B"});
            window.loaded = id => S.current === id && S.sessionLoad?.status === "loaded";
            window.fixtureRequired = () => { modal("Required decision", "Select explicitly.", {canDismiss:false}); };
            window.delaySession = () => {
              const normal = request;
              request = async r => {
                if (r.type === "get_session_page" && r.id === "A") {
                  request = normal;
                  await new Promise(resolve => { window.finishRestore = resolve; });
                }
                return normal(r);
              };
            };
            window.readyA = () => S.current === "A" && S.sessionLoad?.status === "loaded";
            window.largeHistory = () => {
              const filler = '{"fixture":"retained"}';
              let reads = 0, parses = 0;
              const parse = JSON.parse;
              JSON.parse = (s, ...args) => {
                if (s === filler) parses++;
                return parse(s, ...args);
              };
              const source = Array.from({length:10000}, (_,seq) => ({
                id:"A-"+seq, seq, role:"assistant", meta:filler,
                content:seq === 5000 || seq === 5001 ? "Retained signal" : "Other text "+seq
              }));
              source[5000].content = "Retained **signal**";
              source[2000].content = "> ~~~mermaid\n> graph TD; A-->B\n> ~~~";
              data.A = source;
              S.messages = new Proxy(source, { get(target,key) {
                if (typeof key==="string" && /^\d+$/.test(key)) reads++;
                return target[key];
              }});
              S.follow = true;
              renderHistory({newContent:true});
              window.findCounts = () => {
                const result = {reads, parses};
                reads = parses = 0;
                return result;
              };
              window.replaceHit = () => {
                onEvent({type:"message_complete",session_id:"A",message:{...source[5000],content:"Changed"}});
              };
              window.editHit = () => {
                data.A = data.A.slice();
                data.A[5002] = {...data.A[5002],meta:JSON.stringify({tool_calls:[{function:{name:"fixture",arguments:"Retained signal"}}]})};
                return onEvent({type:"messages_edited",session_id:"A",metadata_only:true});
              };
              window.replayHits = () => {
                data.A = data.A.map(m=>m.seq===5001 ? {...m,content:"New version"} : m);
                onEvent({type:"messages_edited",session_id:"A"});
              };
              window.doneCounts = () => { JSON.parse = parse; };
            };
            window.syncOnRestore = () => {
              // A viewport update can land after opening a disclosure but before
              // the browser dispatches toggle and creates its scrollable payload.
              const observer = new MutationObserver(() => {
                const chip = document.querySelector('[data-message-id="A-30"] details[open]');
                if (!chip || chip.querySelector("pre")) return;
                observer.disconnect();
                syncViewport();
                window.syncedBeforePayload = true;
              });
              observer.observe($("transcript"), {subtree:true, attributes:true, attributeFilter:["open"]});
            };
            window.fixtureReading = () => [...document.querySelectorAll('[data-message-id="A-37"] p')]
              .find(p=>p.textContent==="Long paragraph 83")?.getBoundingClientRect().top-$("transcript").getBoundingClientRect().top;
            renderHistory(); renderChrome(); S.navigation.changed();
          };
        """
        page.route("**/app.js*", lambda route: route.fulfill(body=source[:end]+hook+source[end:], content_type="text/javascript"))
        base = f"http://127.0.0.1:{server.server_port}/"
        page.goto(base)
        page.evaluate("prepareLinks()")

        def settle():
            page.evaluate("() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))))")

        def visible_hit(row):
            # A mark with a nonempty bounding box can still be obscured by
            # a closed details or clipped by the Tool payload's own scrollport.
            settle()
            page.wait_for_function("""id => {
              const mark = document.querySelector('[data-message-id="' + id + '"] mark.message-find-match');
              if (!mark) return false;
              const rect = mark.getBoundingClientRect();
              return document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2) === mark;
            }""", arg=row)

        def tool_position():
            return page.locator('[data-message-id="A-30"] details[open] pre').evaluate("""pre => [
              pre.scrollTop, pre.getBoundingClientRect().top - document.getElementById('transcript').getBoundingClientRect().top
            ]""")

        page.keyboard.press("Control+f")
        query = page.get_by_role("searchbox",name="Find in Session")
        query.fill("searchable")
        page.wait_for_selector('[data-message-id="A-5"] details[open] mark.message-find-match')
        assert page.locator("#message-find-count").inner_text() == "1 of 2"
        query.press("Enter")
        page.wait_for_selector('[data-message-id="A-150"] mark.message-find-match')
        query.press("Shift+Enter")
        visible_hit("A-5")
        query.fill("lowerhit")
        visible_hit("A-30")
        assert page.locator("#message-find-count").inner_text() == "1 of 3"
        assert tool_position()[0] > 0
        page.locator("#message-next").click()
        visible_hit("A-31")
        assert page.locator('[data-message-id="A-31"] pre').evaluate("pre => pre.scrollTop > 0")
        def preceding_hits():
            return page.locator("mark.message-find-match").evaluate("""m => {
              const range = document.createRange();
              range.selectNodeContents(m.closest("pre"));
              range.setEndBefore(m);
              return range.toString().split("lowerhit").length - 1;
            }""")

        assert preceding_hits() == 0
        page.locator("#message-next").click()
        visible_hit("A-31")
        assert page.locator("#message-find-count").inner_text() == "3 of 3"
        assert preceding_hits() == 1
        page.locator("#message-prev").click()
        visible_hit("A-31")
        assert page.locator("#message-find-count").inner_text() == "2 of 3"
        assert preceding_hits() == 0
        query.fill("inside generated instructions")
        visible_hit("A-32")
        assert page.locator('[data-message-id="A-32"] details.generated-details[open]').count() == 1
        assert page.locator('[data-message-id="A-31"] details[open]').count() == 1, "do not reset another disclosure"
        # Count rendered text, not Markdown delimiters or generated status.
        query.fill("build passed")
        visible_hit("A-20")
        assert page.locator("#message-find-count").inner_text() == "1 of 2"
        assert "".join(page.locator("mark.message-find-match").all_text_contents()) == "build passed"
        query.press("Enter")
        visible_hit("A-21")
        assert page.locator("#message-find-count").inner_text() == "2 of 2"
        query.fill("done")
        for i in (1, 2):
            visible_hit("A-22")
            assert page.locator("#message-find-count").inner_text() == f"{i} of 2"
            mark = page.locator("details.result > pre mark.message-find-match")
            assert mark.count() == 1
            assert mark.evaluate("m => m.previousSibling.textContent.includes('done')") == (i == 2)
            if i == 1:
                query.press("Enter")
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
        assert page.evaluate("fixtureRelay(false)") == base + "#k=fixture-only&s=A"
        page.evaluate("history.replaceState(history.state, '', '?fixture=1')")
        row.locator(".msg-menu").evaluate("el=>el.click()")
        page.get_by_role("menuitem", name="Copy link", exact=True).click()
        original = page.evaluate("navigator.clipboard.readText()")
        assert original == base + "#s=A&m=5&i=A-5"
        assert page.evaluate("fixtureRelay(true)") == base + "#s=A"
        assert set(page.evaluate("history.state")) == {"formlessNavigation", "position"}
        # Persisted system notes have a sequence, but no edit or fork action.
        page.evaluate("location.hash='s=A&m=6'")
        note = page.locator('[data-message-id="A-6"].message-target')
        note.wait_for(state="attached", timeout=5000)
        note.locator(".msg-menu").evaluate("el=>el.click()", timeout=2500)
        assert page.get_by_role("menuitem", name="Fork from here").count() == 0
        page.get_by_role("menuitem", name="Copy link", exact=True).click()
        assert page.evaluate("navigator.clipboard.readText()") == base + "#s=A&m=6&i=A-6"
        page.get_by_role("button",name="Sessions",exact=True).click()
        page.evaluate("showHits('A')")
        page.locator("#search-results .hit").click()
        page.wait_for_selector('[data-message-id="A-5"] mark.message-find-match')
        assert not page.locator("#sidebar").evaluate("el=>el.classList.contains('open')"), "same-Session hit left drawer covering the destination"
        page.get_by_role("button",name="Sessions",exact=True).click()
        page.evaluate("showHits()")
        page.locator("#search-results .hit").click()
        page.wait_for_selector('[data-message-id="B-5"] mark.message-find-match')
        page.evaluate("() => { fixtureModal(); fixtureModal('Nested'); }")
        page.get_by_role("dialog",name="Nested").wait_for()
        page.go_back()
        page.get_by_role("dialog",name="Nested").wait_for(state="detached")
        page.get_by_role("dialog",name="Test modal").wait_for()
        page.go_back()
        page.get_by_role("dialog",name="Test modal").wait_for(state="detached")
        assert page.locator('[data-message-id="B-5"]').count() == 1
        page.go_back()
        page.wait_for_selector('[data-message-id^="A-"]', state="attached")
        page.wait_for_function("document.querySelector('#sidebar').classList.contains('open')")
        page.go_back()
        page.wait_for_function("!document.querySelector('#sidebar').classList.contains('open')")
        # A completed answer must not move a hit or erase its unread state.
        page.locator("#find-session").click()
        query.fill("Long paragraph 83")
        visible_hit("A-37")
        page.evaluate("fixtureAppend()")
        page.locator("#jump").wait_for()
        settle()
        offset = page.evaluate("fixtureReading()")
        page.evaluate("location.hash='s=B&m=0'")
        page.wait_for_selector('[data-message-id="B-0"].message-target')
        assert not page.locator("#message-find").is_visible()
        assert page.locator("#message-query").input_value() == ""
        assert page.locator("#message-find-count").text_content() == ""
        assert page.locator("#message-next").is_disabled()
        page.go_back()
        page.wait_for_function("Number.isFinite(fixtureReading())")
        settle()
        assert abs(page.evaluate("fixtureReading()") - offset) <= 1
        page.locator("#jump").click()
        page.wait_for_selector('[data-message-id="A-200"] .bubble')
        assert not page.locator("#jump").is_visible()

        # Back restores even the nested scroll offset without opening a sibling.
        page.keyboard.press("Meta+f")
        query.fill("lowerhit")
        visible_hit("A-30")
        query.press("Escape")
        settle()
        before = tool_position()
        page.evaluate("location.hash='s=B&m=5'")
        page.wait_for_selector('[data-message-id="B-5"].message-target details[open]')
        page.evaluate("syncOnRestore()")
        page.go_back()
        page.wait_for_selector('[data-message-id="A-30"] details[open] pre')
        settle()
        after = tool_position()
        assert page.evaluate("window.syncedBeforePayload")
        assert all(abs(a - b) <= 1 for a, b in zip(before, after)), (before, after)
        assert page.locator('[data-message-id="A-31"] details[open]').count() == 0

        # Closing a modal manually should consume its Back entry. The next
        # Back returns from the message, then goes directly to the prior view.
        page.locator('#tabs [data-view="proposals"]').click()
        page.locator('#tabs [data-view="chat"]').click()
        page.evaluate("location.hash='s=B&m=150'")
        page.wait_for_selector('[data-message-id="B-150"].message-target')
        page.evaluate("() => { fixtureModal(); }")
        page.get_by_role("dialog", name="Test modal").get_by_role("button", name="Close").click()
        settle()
        page.go_back()
        page.wait_for_selector('[data-message-id="A-30"]')
        page.go_back()
        page.locator("#view-proposals").wait_for()
        page.go_back()
        page.locator("#view-chat").wait_for()

        # A decision that cannot be dismissed must stay focused with its
        # background inert and its history entry intact, even on repeated Back.
        page.evaluate("fixtureRequired()")
        decision = page.get_by_role("dialog", name="Required decision")
        decision.wait_for()
        decision_step = page.evaluate("history.state.position")
        for _ in range(2):
            page.go_back()
            settle()
            assert decision.evaluate("el => el.contains(document.activeElement) && document.getElementById('app').inert")
            assert page.evaluate("history.state.position") == decision_step
        decision.get_by_role("button", name="Close").click()
        page.wait_for_function("pos => history.state.position === pos - 1", arg=decision_step)

        # The first Back waits on a Session snapshot. The second one selects
        # an older view; the delayed response must not navigate away from it.
        page.locator('#tabs [data-view="proposals"]').click()
        page.locator('#tabs [data-view="chat"]').click()
        page.evaluate("location.hash='s=B&m=150'")
        page.wait_for_selector('[data-message-id="B-150"].message-target')
        page.evaluate("delaySession()")
        page.go_back()
        page.wait_for_function("typeof window.finishRestore === 'function'")
        page.go_back()
        page.locator("#view-proposals").wait_for()
        selected = page.evaluate("history.state.position")
        page.evaluate("finishRestore()")
        page.wait_for_function("readyA()")
        settle()
        assert page.locator("#view-proposals").is_visible()
        assert page.evaluate("history.state.position") == selected
        page.go_back()
        page.locator("#view-chat").wait_for()

        # A shared link must not retarget a replacement at the same sequence.
        page.evaluate("fixtureRerun()")
        page.wait_for_function("readyA()")
        page.evaluate("url => location.href=url", original)
        page.wait_for_function("document.getElementById('status-note').textContent === 'This message is unavailable in the Session.'")
        assert page.locator(".message-target").count() == 0
        page.evaluate("location.hash='s=A&m=5'")  # legacy sequence-only link
        replacement = page.locator('[data-message-id="replacement+5&v=2"].message-target')
        replacement.wait_for()
        replacement.locator(".msg-menu").evaluate("el=>el.click()")
        page.get_by_role("menuitem", name="Copy link", exact=True).click()
        updated = page.evaluate("navigator.clipboard.readText()")
        assert updated == base + "#s=A&m=5&i=replacement%2B5%26v%3D2"
        page.evaluate("location.hash='s=B&m=150'")
        page.wait_for_function("loaded('B')")
        page.evaluate("url => location.href=url", updated)
        replacement.wait_for()
        assert page.evaluate("location.hash") == ""

        # Count actual array reads and metadata parses, not wall-clock time.
        # Repeated navigation between adjacent hits touches just the window.
        page.evaluate("largeHistory()")
        page.keyboard.press("Control+f")
        page.evaluate("findCounts()")
        query.fill("Retained signal")
        visible_hit("A-5000")
        cold = page.evaluate("findCounts()")
        assert cold["reads"] >= 10000 and cold["parses"] >= 10000, cold
        for key, row in [("Enter", "A-5001"), ("Shift+Enter", "A-5000")] * 2:
            query.press(key)
            visible_hit(row)
            cost = page.evaluate("findCounts()")
            assert cost["reads"] < 250 and cost["parses"] < 250, cost
        page.evaluate("doneCounts()")
        assert not diagrams, "Find must not load Mermaid while scanning unmounted Markdown"

        # Same-array completion, metadata-only Tool edit, replacement snapshot
        # and Session switches must all discard earlier search results.
        for change, row, count in [
            ("replaceHit()", "A-5001", "1 of 1"),
            ("editHit()", "A-5002", "2 of 2"),
            ("replayHits()", "A-5002", "1 of 1"),
        ]:
            page.evaluate(change)
            page.wait_for_function("readyA()")
            settle()
            query.press("Enter")
            visible_hit(row)
            assert page.locator("#message-find-count").inner_text() == count
        page.evaluate("location.hash='s=B&m=5'")
        page.wait_for_selector('[data-message-id="B-5"].message-target')
        page.keyboard.press("Control+f")
        assert query.input_value() == ""
        query.fill("Retained signal")
        assert page.locator("#message-find-count").inner_text() == "No matches"
        # Opening Activity is an overlay on a phone, not a route on desktop.
        query.press("Escape")
        step_b = page.evaluate("history.state.position")
        page.locator("#notes-btn").click()
        page.locator("#notes-panel").wait_for()
        assert page.evaluate("history.state.position") == step_b + 1
        page.evaluate("() => { fixtureModal(); }")
        page.get_by_role("dialog", name="Test modal").wait_for()
        page.go_back()
        page.get_by_role("dialog", name="Test modal").wait_for(state="detached")
        assert page.locator("#notes-panel").is_visible()
        page.go_back()
        page.locator("#notes-panel").wait_for(state="hidden")
        assert page.evaluate("loaded('B') && document.activeElement.id === 'notes-btn'")
        assert page.evaluate("history.state.position") == step_b
        page.locator("#notes-btn").click()
        page.locator("#notes-close").click()
        page.wait_for_function("step => history.state.position === step", arg=step_b)
        page.go_back()
        page.wait_for_function("loaded('A')")
        page.set_viewport_size({"width": 1280, "height": 820})
        settle()
        desktop = page.evaluate("history.state.position")
        page.locator("#notes-btn").click()
        page.locator("#notes-panel").wait_for()
        assert page.evaluate("history.state.position") == desktop
        page.locator("#notes-close").click()
        page.set_viewport_size(playwright.devices["Pixel 5"]["viewport"])
        settle()

        # A docked Activity can become a drawer when the window narrows.
        # Keep both tabs underneath it, including the first mobile route.
        wide = {"width": 1280, "height": 820}
        narrow = playwright.devices["Pixel 5"]["viewport"]
        page.set_viewport_size(wide)
        settle()
        # Start at the end of the trail: the Forward case is tested below.
        page.locator('#tabs [data-view="tools"]').click()
        page.locator('#tabs [data-view="chat"]').click()
        start = page.evaluate("history.state.position")
        page.locator("#notes-btn").click()
        page.set_viewport_size(narrow)
        page.wait_for_function("start => history.state.position === start + 1", arg=start)
        page.locator('#tabs [data-view="proposals"]').click()
        page.locator('#tabs [data-view="tools"]').click()
        page.locator("#view-tools").wait_for()
        assert page.locator("#notes-panel").is_visible()
        page.go_back()
        page.locator("#notes-panel").wait_for(state="hidden")
        assert page.locator("#view-tools").is_visible()
        for move, view in [(page.go_back, "proposals"), (page.go_back, "chat"),
                           (page.go_forward, "proposals"), (page.go_forward, "tools")]:
            move()
            page.locator("#view-" + view).wait_for()
            assert not page.locator("#notes-panel").is_visible()
        # Widening consumes the overlay slot, not the current tab.
        page.locator("#notes-btn").click()
        page.set_viewport_size(wide)
        page.wait_for_function("start => history.state.position === start + 2", arg=start)
        page.go_back()
        page.locator("#view-proposals").wait_for()
        assert page.locator("#notes-panel").is_visible()
        page.locator("#notes-close").click()
        page.go_back()
        page.locator("#view-chat").wait_for()
        page.set_viewport_size(narrow)
        settle()

        # Activity follows a mobile tab switch. Close or Back must uncover
        # exactly one bare destination, never reopen the drawer on either tab.
        for close_by_button in (True, False):
            start = page.evaluate("history.state.position")
            page.locator("#notes-btn").click()
            page.locator('#tabs [data-view="proposals"]').click()
            page.locator("#view-proposals").wait_for()
            assert page.locator("#notes-panel").is_visible()
            if close_by_button:
                page.locator("#notes-close").click()
            else:
                page.go_back()
            page.locator("#notes-panel").wait_for(state="hidden")
            page.wait_for_function("start => history.state.position === start + 1", arg=start)
            assert page.locator("#view-proposals").is_visible()
            for move, view in [(page.go_back, "chat"), (page.go_forward, "proposals"), (page.go_back, "chat")]:
                move()
                page.locator("#view-" + view).wait_for()
                assert not page.locator("#notes-panel").is_visible()
                assert page.evaluate("loaded('A')")

        # Chat has a Sessions drawer at 780px; other tabs use the switcher.
        # Resize either way without dropping a decision or resurrecting
        # the old Session's layers after selecting a different Session.
        tablet = {"width": 780, "height": 820}
        activity = page.locator("#notes-panel")
        sessions = page.locator("#sidebar.open")
        for view, target in (("chat", "tools"), ("tools", "proposals"), ("proposals", "chat")):
            page.set_viewport_size(tablet)
            page.locator(f'#tabs [data-view="{view}"]').click()
            page.locator("#notes-btn").click()
            if view == "chat":
                page.locator("#menu-btn").click()
                sessions.wait_for()
            drawers = page.evaluate("history.state.position")
            for required in (False, True):
                page.evaluate("() => { " + ("fixtureRequired()" if required else "fixtureModal()") + " }")
                dialog = page.get_by_role("dialog", name="Required decision" if required else "Test modal")
                for size in (wide, tablet):
                    page.set_viewport_size(size)
                    settle()
                    assert dialog.evaluate("e => e.contains(document.activeElement) && document.getElementById('app').inert")
                    assert page.evaluate("history.state.position") == drawers + 1
                page.go_back()
                if required:
                    settle()
                    assert dialog.evaluate("e => e.contains(document.activeElement)")
                    dialog.get_by_role("button", name="Close").click()
                dialog.wait_for(state="detached")
                page.wait_for_function("step => history.state.position === step", arg=drawers)
                assert activity.is_visible() and sessions.is_visible() == (view == "chat")
            if view == "chat":
                page.locator('[data-session-id="B"] .session-open').click()
            else:
                page.keyboard.press("Control+k")
                switcher = page.get_by_role("textbox", name="Find a Session")
                switcher.fill("Second")
                drawers = page.evaluate("history.state.position")
                switcher.press("Enter")
            page.wait_for_function("loaded('B')")
            assert activity.is_visible() and not sessions.count()
            page.locator("#notes-close").click()
            page.wait_for_function("step => history.state.position === step", arg=drawers)
            for move, session, tab in ((page.go_back, "A", view), (page.go_forward, "B", "chat"), (page.go_back, "A", view)):
                move()
                page.wait_for_function("id => loaded(id)", arg=session)
                page.locator("#view-" + tab).wait_for()
                assert not sessions.count() and not activity.is_visible() and not page.get_by_role("dialog").count()

            # A passive layout change must not push over the Forward tab.
            page.set_viewport_size(wide)
            settle()
            page.locator("#notes-btn").click()
            page.locator(f'#tabs [data-view="{target}"]').click()
            page.go_back()
            page.locator("#view-" + view).wait_for()
            base_step = page.evaluate("history.state.position")
            for size in (tablet, wide):
                page.set_viewport_size(size)
                settle()
                assert activity.is_visible() == (size == wide)
                assert page.evaluate("history.state.position") == base_step
            page.go_forward()
            page.locator("#view-" + target).wait_for()
            assert activity.is_visible()
            page.locator("#notes-close").click()
        page.set_viewport_size(narrow)
        settle()

        # Forward must skip the already dismissed switcher, not return to A.
        page.keyboard.press("Control+k")
        picker = page.get_by_role("textbox", name="Find a Session")
        picker.fill("Second")
        picker.press("Enter")
        page.wait_for_function("loaded('B')")
        page.go_back()
        page.wait_for_function("loaded('A')")
        page.go_forward()
        page.wait_for_function("loaded('B')")
        assert not picker.count()
        assert not page.locator("#notes-panel").is_visible()

        # A → (switcher) → deleted B → C must be traversable both ways.
        page.evaluate("location.hash='s=C&m=4'")
        page.wait_for_function("loaded('C')")
        page.evaluate("deleteSecond()")
        for _ in range(2):
            page.go_back()
            page.wait_for_function("loaded('A')")
            page.go_forward()
            page.wait_for_function("loaded('C')")
            assert not picker.count()
        assert not errors, errors
        print("PASS visible Tool inputs/results, cached Find, Session links, saved reading, required dialog, responsive drawer stack and Back/Forward")
        browser.close()
finally:
    server.shutdown()
    server.server_close()
    thread.join()
